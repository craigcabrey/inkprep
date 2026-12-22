use image::RgbImage;

use super::color::srgb_u8_to_linear;
use super::{PREVIEW_JPEG_QUALITY, PipelineError, encode_jpeg_444};

/// Display-only muted reflective approximations for the Aura Ink 10" 9-color Spectra 6 palette:
/// Black, White, Off-White, Red, Yellow, Mustard Yellow, Orange, Green, Blue.
pub const SPECTRA6_PALETTE: [[u8; 3]; 9] = [
    [26, 26, 28],    // Black
    [242, 238, 229], // White
    [224, 214, 194], // Off-White
    [178, 42, 42],   // Red
    [224, 196, 52],  // Yellow
    [188, 146, 44],  // Mustard Yellow
    [208, 104, 42],  // Orange
    [56, 128, 72],   // Green
    [42, 78, 152],   // Blue
];

/// Simulates the 9-color Aura Ink Spectra 6 reflective display using Floyd-Steinberg
/// error diffusion in linear RGB. Strictly for on-screen preview — never for upload.
pub fn simulate_spectra6(img: &RgbImage) -> RgbImage {
    let w = img.width() as usize;
    let h = img.height() as usize;
    if w == 0 || h == 0 {
        return img.clone();
    }

    let palette_lin: [[f32; 3]; 9] = std::array::from_fn(|i| {
        let p = SPECTRA6_PALETTE[i];
        [
            srgb_u8_to_linear(p[0]),
            srgb_u8_to_linear(p[1]),
            srgb_u8_to_linear(p[2]),
        ]
    });

    let mut work: Vec<[f32; 3]> = img
        .as_chunks::<3>()
        .0
        .iter()
        .map(|px| {
            [
                srgb_u8_to_linear(px[0]),
                srgb_u8_to_linear(px[1]),
                srgb_u8_to_linear(px[2]),
            ]
        })
        .collect();

    let mut out = vec![0u8; w * h * 3];

    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            let cur = [
                work[idx][0].clamp(0.0, 1.0),
                work[idx][1].clamp(0.0, 1.0),
                work[idx][2].clamp(0.0, 1.0),
            ];

            let mut best_i = 0usize;
            let mut best_d2 = f32::INFINITY;
            for (i, pal) in palette_lin.iter().enumerate() {
                let dr = cur[0] - pal[0];
                let dg = cur[1] - pal[1];
                let db = cur[2] - pal[2];
                let d2 = dr * dr + dg * dg + db * db;
                if d2 < best_d2 {
                    best_d2 = d2;
                    best_i = i;
                }
            }

            let chosen_lin = palette_lin[best_i];
            let chosen_srgb = SPECTRA6_PALETTE[best_i];
            let out_off = idx * 3;
            out[out_off] = chosen_srgb[0];
            out[out_off + 1] = chosen_srgb[1];
            out[out_off + 2] = chosen_srgb[2];

            let err = [
                cur[0] - chosen_lin[0],
                cur[1] - chosen_lin[1],
                cur[2] - chosen_lin[2],
            ];

            if x + 1 < w {
                add_err(&mut work[idx + 1], err, 7.0 / 16.0);
            }
            if y + 1 < h {
                let next_row = (y + 1) * w;
                if x > 0 {
                    add_err(&mut work[next_row + x - 1], err, 3.0 / 16.0);
                }
                add_err(&mut work[next_row + x], err, 5.0 / 16.0);
                if x + 1 < w {
                    add_err(&mut work[next_row + x + 1], err, 1.0 / 16.0);
                }
            }
        }
    }

    RgbImage::from_raw(img.width(), img.height(), out).expect("buffer matches dimensions")
}

#[inline]
fn add_err(px: &mut [f32; 3], err: [f32; 3], factor: f32) {
    px[0] += err[0] * factor;
    px[1] += err[1] * factor;
    px[2] += err[2] * factor;
}

/// Renders the display-only Spectra 6 preview as a JPEG (quality 85, 4:4:4).
pub fn render_eink_preview(img: &RgbImage) -> Result<Vec<u8>, PipelineError> {
    let dithered = simulate_spectra6(img);
    encode_jpeg_444(&dithered, PREVIEW_JPEG_QUALITY)
}
