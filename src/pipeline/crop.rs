use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer, images::Image};
use image::{RgbImage, imageops};

use super::{CropRect, FRAME_LONG_EDGE, FRAME_SHORT_EDGE, Orientation, PipelineError};

/// Determines exact output pixel dimensions (`1600x1200` or `1200x1600`).
pub fn resolve_target_size(src_w: u32, src_h: u32, orientation: Orientation) -> (u32, u32) {
    match orientation {
        Orientation::Landscape => (FRAME_LONG_EDGE, FRAME_SHORT_EDGE),
        Orientation::Portrait => (FRAME_SHORT_EDGE, FRAME_LONG_EDGE),
        Orientation::Auto => {
            if src_w >= src_h {
                (FRAME_LONG_EDGE, FRAME_SHORT_EDGE)
            } else {
                (FRAME_SHORT_EDGE, FRAME_LONG_EDGE)
            }
        }
    }
}

/// Sanitizes a normalized crop rect (handles NaN/Inf/out-of-bounds) and fits/expands it
/// inside source bounds to match the exact target aspect ratio without distortion.
pub fn sanitize_and_fit_crop(
    rect: CropRect,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> CropRect {
    let sw = src_w.max(1) as f64;
    let sh = src_h.max(1) as f64;
    let target_aspect = dst_w.max(1) as f64 / dst_h.max(1) as f64;

    let valid =
        rect.x.is_finite() && rect.y.is_finite() && rect.w.is_finite() && rect.h.is_finite();
    if !valid {
        return center_crop_rect(src_w, src_h, dst_w, dst_h);
    }

    let mut x = (rect.x as f64).clamp(0.0, 1.0);
    let mut y = (rect.y as f64).clamp(0.0, 1.0);
    let mut w = (rect.w as f64).clamp(1e-3, 1.0);
    let mut h = (rect.h as f64).clamp(1e-3, 1.0);

    if x + w > 1.0 {
        if w >= 1.0 {
            x = 0.0;
            w = 1.0;
        } else {
            x = (1.0 - w).max(0.0);
        }
    }
    if y + h > 1.0 {
        if h >= 1.0 {
            y = 0.0;
            h = 1.0;
        } else {
            y = (1.0 - h).max(0.0);
        }
    }

    let cx = (x + w * 0.5) * sw;
    let cy = (y + h * 0.5) * sh;
    let mut pw = (w * sw).max(1.0);
    let mut ph = (h * sh).max(1.0);

    // Adjust box to exact target aspect ratio by expanding inside source bounds first,
    // shrinking only when expanding would exceed the source image dimension.
    let current_aspect = pw / ph;
    if current_aspect > target_aspect {
        let expanded_h = pw / target_aspect;
        if expanded_h <= sh {
            ph = expanded_h;
        } else {
            ph = sh;
            pw = (ph * target_aspect).min(sw);
        }
    } else if current_aspect < target_aspect {
        let expanded_w = ph * target_aspect;
        if expanded_w <= sw {
            pw = expanded_w;
        } else {
            pw = sw;
            ph = (pw / target_aspect).min(sh);
        }
    }

    let px = (cx - pw * 0.5).clamp(0.0, (sw - pw).max(0.0));
    let py = (cy - ph * 0.5).clamp(0.0, (sh - ph).max(0.0));

    CropRect {
        x: (px / sw) as f32,
        y: (py / sh) as f32,
        w: (pw / sw) as f32,
        h: (ph / sh) as f32,
    }
}

fn center_crop_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> CropRect {
    let sw = src_w.max(1) as f64;
    let sh = src_h.max(1) as f64;
    let target_aspect = dst_w.max(1) as f64 / dst_h.max(1) as f64;
    let src_aspect = sw / sh;

    let (pw, ph) = if src_aspect > target_aspect {
        (sh * target_aspect, sh)
    } else {
        (sw, sw / target_aspect)
    };
    let px = (sw - pw) * 0.5;
    let py = (sh - ph) * 0.5;

    CropRect {
        x: (px / sw) as f32,
        y: (py / sh) as f32,
        w: (pw / sw) as f32,
        h: (ph / sh) as f32,
    }
}

/// Computes an automatic normalized crop rectangle maximizing a combined saliency map of:
/// - local luminance edge magnitude (Sobel),
/// - warm skin-tone likelihood in YCbCr,
/// - gentle center bias so blank walls/corners do not pull framing away from the subject.
pub fn auto_crop_rect(src: &RgbImage, dst_w: u32, dst_h: u32) -> CropRect {
    let (src_w, src_h) = src.dimensions();
    if src_w == 0 || src_h == 0 {
        return CropRect {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
        };
    }

    let target_aspect = dst_w as f64 / dst_h as f64;
    let src_aspect = src_w as f64 / src_h as f64;
    if (src_aspect - target_aspect).abs() / target_aspect < 0.005 {
        return CropRect {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
        };
    }

    let scale = (160.0 / src_w as f64).min(240.0 / src_h as f64).min(1.0);
    let ww = ((src_w as f64 * scale).round() as u32).max(1);
    let wh = ((src_h as f64 * scale).round() as u32).max(1);

    let work = if ww == src_w && wh == src_h {
        src.clone()
    } else {
        imageops::resize(src, ww, wh, imageops::FilterType::Triangle)
    };

    let w_usize = ww as usize;
    let h_usize = wh as usize;
    let mut luma = vec![0.0f32; w_usize * h_usize];
    let mut skin = vec![0.0f32; w_usize * h_usize];

    for y in 0..h_usize {
        for x in 0..w_usize {
            let p = work.get_pixel(x as u32, y as u32);
            let r = p[0] as f32;
            let g = p[1] as f32;
            let b = p[2] as f32;
            let y_val = 0.299 * r + 0.587 * g + 0.114 * b;
            let cb = 128.0 - 0.168_736 * r - 0.331_264 * g + 0.5 * b;
            let cr = 128.0 + 0.5 * r - 0.418_688 * g - 0.081_312 * b;

            let idx = y * w_usize + x;
            luma[idx] = y_val;

            // Soft Gaussian skin-tone likelihood inside/near YCbCr skin box.
            if y_val > 35.0 && (72.0..=132.0).contains(&cb) && (128.0..=178.0).contains(&cr) {
                let dcb = (cb - 102.0) / 18.0;
                let dcr = (cr - 153.0) / 14.0;
                let mut w_skin = (-0.5 * (dcb * dcb + dcr * dcr)).exp();
                // Slightly reduce weight right outside the core [77..127] x [133..173] box.
                if !(77.0..=127.0).contains(&cb) || !(133.0..=173.0).contains(&cr) {
                    w_skin *= 0.45;
                }
                let luma_gate = ((y_val - 35.0) / 35.0).clamp(0.0, 1.0);
                skin[idx] = w_skin * luma_gate;
            }
        }
    }

    // Build summed-area table of combined saliency weights.
    let stride = w_usize + 1;
    let mut integral = vec![0.0f64; (h_usize + 1) * stride];

    for y in 0..h_usize {
        let mut row_sum = 0.0f64;
        let ym1 = y.saturating_sub(1);
        let yp1 = (y + 1).min(h_usize - 1);
        let ny = if h_usize > 1 {
            (y as f32 / (h_usize - 1) as f32) * 2.0 - 1.0
        } else {
            0.0
        };

        for x in 0..w_usize {
            let xm1 = x.saturating_sub(1);
            let xp1 = (x + 1).min(w_usize - 1);
            let nx = if w_usize > 1 {
                (x as f32 / (w_usize - 1) as f32) * 2.0 - 1.0
            } else {
                0.0
            };

            let tl = luma[ym1 * w_usize + xm1];
            let tc = luma[ym1 * w_usize + x];
            let tr = luma[ym1 * w_usize + xp1];
            let ml = luma[y * w_usize + xm1];
            let mr = luma[y * w_usize + xp1];
            let bl = luma[yp1 * w_usize + xm1];
            let bc = luma[yp1 * w_usize + x];
            let br = luma[yp1 * w_usize + xp1];

            let gx = -tl - 2.0 * ml - bl + tr + 2.0 * mr + br;
            let gy = -tl - 2.0 * tc - tr + bl + 2.0 * bc + br;
            let edge_sal = ((gx * gx + gy * gy).sqrt() / 255.0).clamp(0.0, 2.0);

            let center_bias = (-0.5 * ((nx / 0.65).powi(2) + (ny / 0.65).powi(2))).exp();
            let weight =
                (0.05 * center_bias + 0.55 * edge_sal + 1.40 * skin[y * w_usize + x]) as f64;

            row_sum += weight;
            integral[(y + 1) * stride + (x + 1)] = integral[y * stride + (x + 1)] + row_sum;
        }
    }

    // Window dimensions inside working buffer matching target aspect.
    let (win_w, win_h) = if ww as f64 / wh as f64 > target_aspect {
        let h = wh as usize;
        let w = ((wh as f64 * target_aspect).round() as usize).clamp(1, w_usize);
        (w, h)
    } else {
        let w = ww as usize;
        let h = ((ww as f64 / target_aspect).round() as usize).clamp(1, h_usize);
        (w, h)
    };

    let mut best_score = f64::NEG_INFINITY;
    let mut best_x = 0usize;
    let mut best_y = 0usize;

    for wy in 0..=(h_usize - win_h) {
        for wx in 0..=(w_usize - win_w) {
            let x2 = wx + win_w;
            let y2 = wy + win_h;
            let sum = integral[y2 * stride + x2]
                - integral[wy * stride + x2]
                - integral[y2 * stride + wx]
                + integral[wy * stride + wx];
            if sum > best_score {
                best_score = sum;
                best_x = wx;
                best_y = wy;
            }
        }
    }

    let raw = CropRect {
        x: best_x as f32 / w_usize as f32,
        y: best_y as f32 / h_usize as f32,
        w: win_w as f32 / w_usize as f32,
        h: win_h as f32 / h_usize as f32,
    };
    sanitize_and_fit_crop(raw, src_w, src_h, dst_w, dst_h)
}

/// Crops `src` to `rect` and resizes using Lanczos3 to exact `(dst_w, dst_h)`.
pub fn crop_and_resize(
    src: &RgbImage,
    rect: CropRect,
    dst_w: u32,
    dst_h: u32,
) -> Result<RgbImage, PipelineError> {
    if dst_w == 0 || dst_h == 0 {
        return Err(PipelineError::InvalidDimensions {
            width: dst_w,
            height: dst_h,
        });
    }
    let (src_w, src_h) = src.dimensions();
    let fitted = sanitize_and_fit_crop(rect, src_w, src_h, dst_w, dst_h);

    let pw = ((fitted.w as f64 * src_w as f64).round() as u32).clamp(1, src_w);
    let ph = ((fitted.h as f64 * src_h as f64).round() as u32).clamp(1, src_h);
    let px = ((fitted.x as f64 * src_w as f64).round() as u32).min(src_w - pw);
    let py = ((fitted.y as f64 * src_h as f64).round() as u32).min(src_h - ph);

    let cropped = if px == 0 && py == 0 && pw == src_w && ph == src_h {
        src.clone()
    } else {
        imageops::crop_imm(src, px, py, pw, ph).to_image()
    };

    resize_rgb(cropped, dst_w, dst_h)
}

/// Resizes `src` using Lanczos3 to exact `(dst_w, dst_h)`.
pub fn resize_rgb(src: RgbImage, dst_w: u32, dst_h: u32) -> Result<RgbImage, PipelineError> {
    if dst_w == 0 || dst_h == 0 {
        return Err(PipelineError::InvalidDimensions {
            width: dst_w,
            height: dst_h,
        });
    }
    let (src_w, src_h) = src.dimensions();
    if src_w == dst_w && src_h == dst_h {
        return Ok(src);
    }

    let src_image = Image::from_vec_u8(src_w, src_h, src.into_raw(), PixelType::U8x3)
        .map_err(|e| PipelineError::ResizeError(e.to_string()))?;
    let mut dst_image = Image::new(dst_w, dst_h, PixelType::U8x3);
    let mut resizer = Resizer::new();
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3));
    resizer
        .resize(&src_image, &mut dst_image, &options)
        .map_err(|e| PipelineError::ResizeError(e.to_string()))?;

    RgbImage::from_raw(dst_w, dst_h, dst_image.into_vec())
        .ok_or_else(|| PipelineError::ResizeError("failed to construct resized RGB image".into()))
}
