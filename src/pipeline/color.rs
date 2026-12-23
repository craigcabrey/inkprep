use std::sync::OnceLock;

use image::RgbImage;
use moxcms::{
    CicpColorPrimaries, ColorProfile, DataColorSpace, Layout, ProfileText, RenderingIntent,
    TransferCharacteristics, TransformOptions,
};

// D65 reference white point.
const XN: f32 = 0.950_47;
const YN: f32 = 1.000_00;
const ZN: f32 = 1.088_83;

const EPSILON: f32 = 216.0 / 24_389.0; // (6/29)^3
const KAPPA: f32 = 24_389.0 / 27.0; // (29/3)^3

#[derive(Debug, Clone, Copy, Default)]
pub struct Lab {
    pub l: f32,
    pub a: f32,
    pub b: f32,
}

#[inline]
pub fn srgb_u8_to_linear(v: u8) -> f32 {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    let table = LUT.get_or_init(|| {
        let mut t = [0.0f32; 256];
        for (i, slot) in t.iter_mut().enumerate() {
            let s = i as f32 / 255.0;
            *slot = if s <= 0.040_45 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            };
        }
        t
    });
    table[v as usize]
}

#[inline]
pub fn linear_to_srgb_u8(v: f32) -> u8 {
    let x = v.clamp(0.0, 1.0);
    let s = if x <= 0.003_130_8 {
        12.92 * x
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round().clamp(0.0, 255.0) as u8
}

#[inline]
fn f_lab(t: f32) -> f32 {
    if t > EPSILON {
        t.cbrt()
    } else {
        (KAPPA * t + 16.0) / 116.0
    }
}

#[inline]
fn f_lab_inv(t: f32) -> f32 {
    let t3 = t * t * t;
    if t3 > EPSILON {
        t3
    } else {
        (116.0 * t - 16.0) / KAPPA
    }
}

/// Display P3 (D65) linear RGB -> sRGB (D65) linear RGB 3x3 Bradford-verified matrix.
const DISPLAY_P3_TO_SRGB: [[f32; 3]; 3] = [
    [1.224_940_1, -0.224_940_2, 0.0],
    [-0.042_056_9, 1.042_057_1, 0.0],
    [-0.019_637_6, -0.078_636_1, 1.098_273_6],
];

/// Converts a single Display P3 (sRGB transfer function, D65) pixel to sRGB.
#[inline]
pub fn display_p3_to_srgb_pixel(r: u8, g: u8, b: u8) -> [u8; 3] {
    let rp = srgb_u8_to_linear(r);
    let gp = srgb_u8_to_linear(g);
    let bp = srgb_u8_to_linear(b);

    let rs = DISPLAY_P3_TO_SRGB[0][0] * rp
        + DISPLAY_P3_TO_SRGB[0][1] * gp
        + DISPLAY_P3_TO_SRGB[0][2] * bp;
    let gs = DISPLAY_P3_TO_SRGB[1][0] * rp
        + DISPLAY_P3_TO_SRGB[1][1] * gp
        + DISPLAY_P3_TO_SRGB[1][2] * bp;
    let bs = DISPLAY_P3_TO_SRGB[2][0] * rp
        + DISPLAY_P3_TO_SRGB[2][1] * gp
        + DISPLAY_P3_TO_SRGB[2][2] * bp;

    [
        linear_to_srgb_u8(rs),
        linear_to_srgb_u8(gs),
        linear_to_srgb_u8(bs),
    ]
}

/// Converts an entire `RgbImage` from Display P3 (D65, sRGB TRC) to sRGB in place.
pub fn convert_display_p3_to_srgb(img: &mut RgbImage) {
    for px in img.as_chunks_mut::<3>().0.iter_mut() {
        *px = display_p3_to_srgb_pixel(px[0], px[1], px[2]);
    }
}

fn profile_description_lower(profile: &ColorProfile) -> Option<String> {
    let text = match profile.description.as_ref()? {
        ProfileText::PlainString(s) => s.clone(),
        ProfileText::Localizable(items) => items.first()?.value.clone(),
        ProfileText::Description(d) => d.ascii_string.clone(),
    };
    Some(text.to_ascii_lowercase())
}

fn is_srgb_profile(profile: &ColorProfile) -> bool {
    if let Some(cicp) = &profile.cicp
        && cicp.color_primaries == CicpColorPrimaries::Bt709
        && cicp.transfer_characteristics == TransferCharacteristics::Srgb
    {
        return true;
    }

    if let Some(desc) = profile_description_lower(profile) {
        let mentions_srgb = desc.contains("srgb");
        let mentions_other = desc.contains("p3")
            || desc.contains("adobe")
            || desc.contains("2020")
            || desc.contains("prophoto")
            || desc.contains("display")
            || desc.contains("linear")
            || desc.contains("romm");
        if mentions_srgb && !mentions_other {
            return true;
        }
    }

    false
}

/// Converts an `RgbImage` from an embedded ICC profile to sRGB in place using pure-Rust `moxcms`.
///
/// Images with empty, invalid, non-RGB, or already-sRGB profiles are left completely untouched
/// so there is zero overhead and no rounding drift.
pub fn convert_icc_to_srgb(img: &mut RgbImage, icc_bytes: &[u8]) {
    if icc_bytes.is_empty() {
        return;
    }
    let src_profile = match ColorProfile::new_from_slice(icc_bytes) {
        Ok(p) => p,
        Err(e) => {
            tracing::debug!("ignoring unparseable ICC profile: {e}");
            return;
        }
    };
    if src_profile.color_space != DataColorSpace::Rgb {
        tracing::debug!(
            "skipping non-RGB ICC profile conversion: {:?}",
            src_profile.color_space
        );
        return;
    }
    if is_srgb_profile(&src_profile) {
        return;
    }

    let dst_profile = ColorProfile::new_srgb();
    let options = TransformOptions {
        rendering_intent: RenderingIntent::RelativeColorimetric,
        ..Default::default()
    };
    let transform =
        match src_profile.create_transform_8bit(Layout::Rgb, &dst_profile, Layout::Rgb, options) {
            Ok(t) => t,
            Err(e) => {
                tracing::debug!("failed to build ICC -> sRGB transform: {e}");
                return;
            }
        };

    let (w, h) = img.dimensions();
    let mut dst_buf = vec![0u8; img.as_raw().len()];
    if let Err(e) = transform.transform(img.as_raw(), &mut dst_buf) {
        tracing::debug!("failed to apply ICC -> sRGB transform: {e}");
        return;
    }
    if let Some(converted) = RgbImage::from_raw(w, h, dst_buf) {
        *img = converted;
    }
}

#[inline]
pub fn linear_rgb_to_lab(rl: f32, gl: f32, bl: f32) -> Lab {
    let x = (0.412_456_4 * rl + 0.357_576_1 * gl + 0.180_437_5 * bl) / XN;
    let y = (0.212_672_9 * rl + 0.715_152_2 * gl + 0.072_175_0 * bl) / YN;
    let z = (0.019_333_9 * rl + 0.119_192 * gl + 0.950_304_1 * bl) / ZN;

    let fx = f_lab(x);
    let fy = f_lab(y);
    let fz = f_lab(z);

    Lab {
        l: (116.0 * fy - 16.0).clamp(0.0, 100.0),
        a: 500.0 * (fx - fy),
        b: 200.0 * (fy - fz),
    }
}

#[inline]
pub fn srgb_to_lab(r: u8, g: u8, b: u8) -> Lab {
    linear_rgb_to_lab(
        srgb_u8_to_linear(r),
        srgb_u8_to_linear(g),
        srgb_u8_to_linear(b),
    )
}

#[inline]
pub fn lab_to_srgb(lab: Lab) -> [u8; 3] {
    let l = if lab.l.is_finite() {
        lab.l.clamp(0.0, 100.0)
    } else {
        0.0
    };
    let a = if lab.a.is_finite() { lab.a } else { 0.0 };
    let b = if lab.b.is_finite() { lab.b } else { 0.0 };

    let fy = (l + 16.0) / 116.0;
    let fx = fy + a / 500.0;
    let fz = fy - b / 200.0;

    let x = XN * f_lab_inv(fx);
    let y = YN * f_lab_inv(fy);
    let z = ZN * f_lab_inv(fz);

    let rl = 3.240_454_2 * x - 1.537_138_5 * y - 0.498_531_4 * z;
    let gl = -0.969_266 * x + 1.876_010_8 * y + 0.041_556_0 * z;
    let bl = 0.055_643_4 * x - 0.204_025_9 * y + 1.057_225_2 * z;

    [
        linear_to_srgb_u8(rl),
        linear_to_srgb_u8(gl),
        linear_to_srgb_u8(bl),
    ]
}

pub fn rgb_to_lab_buffer(img: &RgbImage) -> Vec<Lab> {
    img.as_chunks::<3>()
        .0
        .iter()
        .map(|px| srgb_to_lab(px[0], px[1], px[2]))
        .collect()
}

pub fn lab_buffer_to_rgb(labs: &[Lab], width: u32, height: u32) -> RgbImage {
    let mut out = Vec::with_capacity((width * height * 3) as usize);
    for &lab in labs {
        out.extend_from_slice(&lab_to_srgb(lab));
    }
    RgbImage::from_raw(width, height, out).expect("buffer size matches width * height * 3")
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Smooth skin-tone mask (`0.0..=1.0`) in CIE Lab centered around warm rosy/peach hues
/// (~35°–65°), moderate chroma (`10..55`), and typical skin lightness (`25..92`).
#[inline]
pub fn skin_tone_mask(lab: Lab) -> f32 {
    let a_gate = smoothstep(1.0, 5.0, lab.a);
    let b_gate = smoothstep(4.0, 9.0, lab.b);
    if a_gate <= 0.0 || b_gate <= 0.0 {
        return 0.0;
    }

    let c = (lab.a * lab.a + lab.b * lab.b).sqrt();
    let c_low = smoothstep(6.0, 12.0, c);
    let c_high = 1.0 - smoothstep(48.0, 62.0, c);

    let l_low = smoothstep(18.0, 28.0, lab.l);
    let l_high = 1.0 - smoothstep(86.0, 96.0, lab.l);

    let mut hue = lab.b.atan2(lab.a).to_degrees();
    if hue < 0.0 {
        hue += 360.0;
    }
    let h_low = smoothstep(22.0, 35.0, hue);
    let h_high = 1.0 - smoothstep(65.0, 78.0, hue);

    (a_gate * b_gate * c_low * c_high * l_low * l_high * h_low * h_high).clamp(0.0, 1.0)
}

/// Computes the median `L*` value in `[0.0, 100.0]` using a fast 256-bin histogram.
pub fn compute_median_l(labs: &[Lab]) -> f32 {
    if labs.is_empty() {
        return 50.0;
    }
    let mut hist = [0usize; 256];
    for lab in labs {
        let bin = (lab.l.clamp(0.0, 100.0) * 2.55).round() as usize;
        hist[bin.min(255)] += 1;
    }
    let target = labs.len() / 2;
    let mut cumulative = 0usize;
    for (bin, count) in hist.iter().enumerate() {
        cumulative += *count;
        if cumulative >= target {
            return bin as f32 / 2.55;
        }
    }
    50.0
}

/// Applies adaptive exposure lift, shadow recovery, soft highlight roll-off,
/// and a gentle monotonic S-curve centered at `L* = 52`.
pub fn apply_tone_curve(labs: &mut [Lab], median_l: f32) {
    let deficit = ((50.0 - median_l) / 32.0).clamp(0.0, 1.0);
    let exposure_amt = deficit * 0.22;

    for lab in labs.iter_mut() {
        let mut l = if lab.l.is_finite() {
            lab.l.clamp(0.0, 100.0)
        } else {
            0.0
        };
        let x = l / 100.0;

        // 1. Adaptive gentle exposure lift (stronger for dark indoor shots, zero for bright shots).
        l += exposure_amt * 55.0 * (1.0 - x).powf(1.3) * x.sqrt();

        // 2. Smooth shadow recovery in [0, 45].
        if l < 45.0 {
            let s = (l / 45.0).clamp(0.0, 1.0);
            l += (2.8 + deficit * 5.2) * s.sqrt() * (1.0 - s);
        }

        // 3. Soft highlight roll-off protecting [80, 100].
        if l > 80.0 {
            let over = (l - 80.0) / 20.0;
            l = 80.0 + 20.0 * (over / (1.0 + 0.10 * over));
        }

        // 4. Gentle strictly-monotonic S-curve around L* = 52.
        let c = ((l - 52.0) / 48.0).clamp(-1.0, 1.0);
        l += 3.6 * c * (1.0 - c * c);

        lab.l = l.clamp(0.0, 100.0);
    }
}

/// Applies skin-tone-aware chroma/vibrance boost in CIE Lab `(a*, b*)`.
/// Muted non-skin colors receive up to ~+26% boost scaled by `1 - C*/100`, while
/// pixels inside the skin-tone mask receive only ~+4% gentle warmth and subtle
/// attenuation of excessive yellow/mustard bias.
pub fn apply_vibrance(labs: &mut [Lab]) {
    for lab in labs.iter_mut() {
        let c = (lab.a * lab.a + lab.b * lab.b).sqrt();
        if c < 0.1 || !c.is_finite() {
            continue;
        }
        let sat_factor = (1.0 - c / 100.0).clamp(0.0, 1.0);
        let mask = skin_tone_mask(*lab);

        let non_skin_boost = 0.26 * sat_factor;
        let skin_boost = 0.04 * sat_factor;
        let scale = 1.0 + non_skin_boost * (1.0 - mask) + skin_boost * mask;

        let mut a = lab.a * scale;
        let mut b = lab.b * scale;

        // Nudge overly yellow/mustard skin bias gently toward natural rosy warmth.
        if mask > 0.0 && a > 1.0 && b > 1.35 * a {
            let target_b = 1.35 * a;
            b += (target_b - b) * (mask * 0.20);
            a += (b - target_b).abs() * 0.015 * mask;
        }

        lab.a = a;
        lab.b = b;
    }
}
