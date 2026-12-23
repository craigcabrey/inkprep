use image::RgbImage;

use super::color::{Lab, linear_rgb_to_lab, srgb_u8_to_linear};
use super::{PREVIEW_JPEG_QUALITY, PipelineError, encode_jpeg_444};

/// Display-only reflective approximations calibrated to real Z Fold 8 measurements of the
/// Aura Ink 10" 9-color Spectra 6 panel:
/// Black, White, Off-White, Red, Yellow, Mustard Yellow, Orange, Green, Blue.
pub const SPECTRA6_PALETTE: [[u8; 3]; 9] = [
    [58, 56, 70],    // Black (elevated cool slate reflectance)
    [240, 236, 224], // White (clean warm paper white)
    [228, 217, 194], // Off-White (warm cream)
    [182, 52, 50],   // Red
    [222, 194, 82],  // Yellow
    [196, 158, 88],  // Mustard Yellow
    [204, 102, 56],  // Orange
    [66, 134, 84],   // Green
    [54, 92, 162],   // Blue
];

/// Slightly damped Floyd-Steinberg error diffusion gain to prevent runaway color buildup
/// across smooth walls and skin-tone gradients.
const ERROR_DIFFUSION_GAIN: f32 = 0.85;

/// Simulates the 9-color Aura Ink Spectra 6 reflective display using CIE Lab ΔE76 nearest-color
/// matching and damped Floyd-Steinberg error diffusion in linear RGB. Returns exact palette
/// pixels. Strictly for on-screen preview — never for upload.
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
    let palette_lab: [Lab; 9] = std::array::from_fn(|i| {
        let p = palette_lin[i];
        linear_rgb_to_lab(p[0], p[1], p[2])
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
            let cur_lab = linear_rgb_to_lab(cur[0], cur[1], cur[2]);

            let mut best_i = 0usize;
            let mut best_d2 = f32::INFINITY;
            for (i, pal) in palette_lab.iter().enumerate() {
                let dl = cur_lab.l - pal.l;
                let da = cur_lab.a - pal.a;
                let db = cur_lab.b - pal.b;
                let d2 = dl * dl + da * da + db * db;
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
                (cur[0] - chosen_lin[0]) * ERROR_DIFFUSION_GAIN,
                (cur[1] - chosen_lin[1]) * ERROR_DIFFUSION_GAIN,
                (cur[2] - chosen_lin[2]) * ERROR_DIFFUSION_GAIN,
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

/// Subtle 3x3 optical viewing-distance softening pass `[1,2,1; 2,16,2; 1,2,1] / 28`,
/// matching arm's-length 200 PPI ink dot blending on the Aura Ink 10" panel.
fn optical_soften(img: &RgbImage) -> RgbImage {
    let w = img.width() as usize;
    let h = img.height() as usize;
    if w == 0 || h == 0 {
        return img.clone();
    }

    const KERNEL: [[u32; 3]; 3] = [[1, 2, 1], [2, 16, 2], [1, 2, 1]];
    const KERNEL_SUM: u32 = 28;

    let src = img.as_raw();
    let mut out = vec![0u8; w * h * 3];

    for y in 0..h {
        let yi = y as isize;
        for x in 0..w {
            let xi = x as isize;
            let mut r = 0u32;
            let mut g = 0u32;
            let mut b = 0u32;

            for (ky, krow) in KERNEL.iter().enumerate() {
                let ny = (yi + ky as isize - 1).clamp(0, h as isize - 1) as usize;
                let row_off = ny * w;
                for (kx, &weight) in krow.iter().enumerate() {
                    let nx = (xi + kx as isize - 1).clamp(0, w as isize - 1) as usize;
                    let off = (row_off + nx) * 3;
                    r += src[off] as u32 * weight;
                    g += src[off + 1] as u32 * weight;
                    b += src[off + 2] as u32 * weight;
                }
            }

            let out_off = (y * w + x) * 3;
            out[out_off] = ((r + KERNEL_SUM / 2) / KERNEL_SUM) as u8;
            out[out_off + 1] = ((g + KERNEL_SUM / 2) / KERNEL_SUM) as u8;
            out[out_off + 2] = ((b + KERNEL_SUM / 2) / KERNEL_SUM) as u8;
        }
    }

    RgbImage::from_raw(img.width(), img.height(), out).expect("buffer matches dimensions")
}

/// Renders the display-only Spectra 6 preview as a JPEG (quality 85, 4:4:4) with subtle
/// optical viewing-distance softening applied after palette dithering.
pub fn render_eink_preview(img: &RgbImage) -> Result<Vec<u8>, PipelineError> {
    let dithered = simulate_spectra6(img);
    let softened = optical_soften(&dithered);
    encode_jpeg_444(&softened, PREVIEW_JPEG_QUALITY)
}
