use super::color::Lab;

const CLAHE_BINS: usize = 256;
const CLAHE_STRENGTH: f32 = 0.35;

/// Fast 5x5 edge-preserving bilateral denoise in CIE Lab space.
/// Range sigma adapts slightly upward for dark indoor shots to smooth skin/shadow noise
/// while preserving crisp edges like eyes and eyelashes.
pub fn bilateral_denoise(labs: &[Lab], width: u32, height: u32, median_l: f32) -> Vec<Lab> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || labs.len() != w * h {
        return labs.to_vec();
    }

    let sigma_l = if median_l < 45.0 {
        (7.5 + (45.0 - median_l) * 0.12).clamp(6.0, 11.0)
    } else {
        6.5
    };
    let sigma_c = sigma_l * 0.9;

    // Precompute 5x5 spatial Gaussian kernel (sigma_s = 1.4).
    let sigma_s = 1.4f32;
    let inv_2_ss2 = 0.5 / (sigma_s * sigma_s);
    let mut spatial = [[0.0f32; 5]; 5];
    for (dy, row) in spatial.iter_mut().enumerate() {
        let oy = dy as isize - 2;
        for (dx, slot) in row.iter_mut().enumerate() {
            let ox = dx as isize - 2;
            *slot = (-((ox * ox + oy * oy) as f32) * inv_2_ss2).exp();
        }
    }

    // Precompute range weight LUTs quantized at 0.25 Lab units (covers 0..64 units).
    let inv_2_sl2 = 0.5 / (sigma_l * sigma_l);
    let inv_2_sc2 = 0.5 / (sigma_c * sigma_c);
    let mut lut_l = [0.0f32; 257];
    let mut lut_c = [0.0f32; 257];
    for i in 0..=256 {
        let d = i as f32 * 0.25;
        let d2 = d * d;
        lut_l[i] = (-d2 * inv_2_sl2).exp();
        lut_c[i] = (-d2 * inv_2_sc2).exp();
    }

    let mut out = vec![Lab::default(); w * h];
    for y in 0..h {
        let y_base = y as isize;
        for x in 0..w {
            let x_base = x as isize;
            let center = labs[y * w + x];

            let mut sum_w_l = 0.0f32;
            let mut sum_l = 0.0f32;
            let mut sum_w_c = 0.0f32;
            let mut sum_a = 0.0f32;
            let mut sum_b = 0.0f32;

            for dy in -2..=2isize {
                let ny = (y_base + dy).clamp(0, h as isize - 1) as usize;
                let sp_row = &spatial[(dy + 2) as usize];
                let row_off = ny * w;
                for dx in -2..=2isize {
                    let nx = (x_base + dx).clamp(0, w as isize - 1) as usize;
                    let n = labs[row_off + nx];
                    let sp = sp_row[(dx + 2) as usize];

                    let dl_idx = ((n.l - center.l).abs() * 4.0).round().min(256.0) as usize;
                    let wl = sp * lut_l[dl_idx];
                    sum_w_l += wl;
                    sum_l += wl * n.l;

                    let da = n.a - center.a;
                    let db = n.b - center.b;
                    let dc_idx = ((da * da + db * db).sqrt() * 4.0).round().min(256.0) as usize;
                    let wc = sp * lut_c[dc_idx];
                    sum_w_c += wc;
                    sum_a += wc * n.a;
                    sum_b += wc * n.b;
                }
            }

            out[y * w + x] = Lab {
                l: (sum_l / sum_w_l).clamp(0.0, 100.0),
                a: sum_a / sum_w_c,
                b: sum_b / sum_w_c,
            };
        }
    }

    out
}

/// Conservative Contrast Limited Adaptive Histogram Equalization (CLAHE) on `L*`
/// with bilinear interpolation across neighboring tile CDFs to avoid tile seams.
pub fn apply_clahe(labs: &mut [Lab], width: u32, height: u32, clip_limit: f32) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || labs.len() != w * h {
        return;
    }

    let tiles_x = if w >= h { 8 } else { 6 }.min(w.max(1));
    let tiles_y = if w >= h { 6 } else { 8 }.min(h.max(1));
    let clip = clip_limit.max(1.0);

    // Build per-tile clipped histograms and normalized CDF lookup tables.
    let mut cdfs = vec![[0.0f32; CLAHE_BINS]; tiles_x * tiles_y];
    for ty in 0..tiles_y {
        let y0 = ty * h / tiles_y;
        let y1 = (ty + 1) * h / tiles_y;
        for tx in 0..tiles_x {
            let x0 = tx * w / tiles_x;
            let x1 = (tx + 1) * w / tiles_x;
            let tile_pixels = (x1 - x0) * (y1 - y0);
            if tile_pixels == 0 {
                continue;
            }

            let mut hist = [0u32; CLAHE_BINS];
            for y in y0..y1 {
                for x in x0..x1 {
                    let bin = l_to_bin(labs[y * w + x].l);
                    hist[bin] += 1;
                }
            }

            let clip_thresh = ((clip * tile_pixels as f32) / CLAHE_BINS as f32)
                .round()
                .max(1.0) as u32;
            let mut excess: u32 = 0;
            for slot in &mut hist {
                if *slot > clip_thresh {
                    excess += *slot - clip_thresh;
                    *slot = clip_thresh;
                }
            }

            let base_add = excess / CLAHE_BINS as u32;
            let rem = (excess % CLAHE_BINS as u32) as usize;
            for (i, slot) in hist.iter_mut().enumerate() {
                *slot += base_add + u32::from(i < rem);
            }

            let cdf = &mut cdfs[ty * tiles_x + tx];
            let mut cumulative = 0u32;
            let inv_total = 100.0 / tile_pixels as f32;
            for (i, &count) in hist.iter().enumerate() {
                cumulative += count;
                cdf[i] = (cumulative as f32 * inv_total).clamp(0.0, 100.0);
            }
        }
    }

    // Apply bilinear interpolation across the 4 nearest tile CDFs.
    let inv_blend = 1.0 - CLAHE_STRENGTH;
    for y in 0..h {
        let fy =
            ((y as f32 + 0.5) * tiles_y as f32 / h as f32 - 0.5).clamp(0.0, (tiles_y - 1) as f32);
        let ty0 = fy.floor() as usize;
        let ty1 = (ty0 + 1).min(tiles_y - 1);
        let wy = fy - ty0 as f32;

        for x in 0..w {
            let fx = ((x as f32 + 0.5) * tiles_x as f32 / w as f32 - 0.5)
                .clamp(0.0, (tiles_x - 1) as f32);
            let tx0 = fx.floor() as usize;
            let tx1 = (tx0 + 1).min(tiles_x - 1);
            let wx = fx - tx0 as f32;

            let lab = &mut labs[y * w + x];
            let orig_l = if lab.l.is_finite() {
                lab.l.clamp(0.0, 100.0)
            } else {
                0.0
            };
            let bin = l_to_bin(orig_l);

            let c00 = cdfs[ty0 * tiles_x + tx0][bin];
            let c10 = cdfs[ty0 * tiles_x + tx1][bin];
            let c01 = cdfs[ty1 * tiles_x + tx0][bin];
            let c11 = cdfs[ty1 * tiles_x + tx1][bin];

            let top = c00 + (c10 - c00) * wx;
            let bot = c01 + (c11 - c01) * wx;
            let eq = top + (bot - top) * wy;

            lab.l = (orig_l * inv_blend + eq * CLAHE_STRENGTH).clamp(0.0, 100.0);
        }
    }
}

#[inline]
fn l_to_bin(l: f32) -> usize {
    let clamped = if l.is_finite() {
        l.clamp(0.0, 100.0)
    } else {
        0.0
    };
    ((clamped * 2.55).round() as usize).min(CLAHE_BINS - 1)
}

/// Subtle separable Gaussian unsharp mask on `L*` with soft thresholding so flat regions
/// stay smooth while fine edges sharpen cleanly.
pub fn apply_unsharp_mask(
    labs: &mut [Lab],
    width: u32,
    height: u32,
    radius: f32,
    amount: f32,
    threshold: f32,
) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || labs.len() != w * h || radius <= 0.0 || amount <= 0.0 {
        return;
    }

    let half = (radius * 2.5).ceil().clamp(1.0, 8.0) as isize;
    let ksize = (half * 2 + 1) as usize;
    let mut kernel = vec![0.0f32; ksize];
    let inv_2r2 = 0.5 / (radius * radius);
    let mut ksum = 0.0f32;
    for (i, slot) in kernel.iter_mut().enumerate() {
        let d = i as isize - half;
        let v = (-((d * d) as f32) * inv_2r2).exp();
        *slot = v;
        ksum += v;
    }
    for slot in &mut kernel {
        *slot /= ksum;
    }

    // Horizontal pass on L*.
    let mut horiz = vec![0.0f32; w * h];
    for y in 0..h {
        let row_off = y * w;
        for x in 0..w {
            let x_base = x as isize;
            let mut acc = 0.0f32;
            for (ki, &kv) in kernel.iter().enumerate() {
                let nx = (x_base + ki as isize - half).clamp(0, w as isize - 1) as usize;
                acc += labs[row_off + nx].l * kv;
            }
            horiz[row_off + x] = acc;
        }
    }

    // Vertical pass + soft-thresholded unsharp application.
    for y in 0..h {
        let y_base = y as isize;
        let row_off = y * w;
        for x in 0..w {
            let mut blur = 0.0f32;
            for (ki, &kv) in kernel.iter().enumerate() {
                let ny = (y_base + ki as isize - half).clamp(0, h as isize - 1) as usize;
                blur += horiz[ny * w + x] * kv;
            }
            let lab = &mut labs[row_off + x];
            let orig = lab.l;
            let diff = orig - blur;
            let abs_diff = diff.abs();
            if abs_diff > threshold {
                let delta = diff.signum() * (abs_diff - threshold) * amount;
                lab.l = (orig + delta).clamp(0.0, 100.0);
            }
        }
    }
}
