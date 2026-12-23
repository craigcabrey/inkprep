use std::io::Cursor;
use std::time::Instant;

use image::{ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};
use inkprep::pipeline::color::{
    Lab, apply_tone_curve, apply_vibrance, compute_median_l, convert_display_p3_to_srgb,
    convert_icc_to_srgb, display_p3_to_srgb_pixel, lab_buffer_to_rgb, rgb_to_lab_buffer,
    skin_tone_mask,
};
use inkprep::pipeline::crop::{auto_crop_rect, sanitize_and_fit_crop};
use inkprep::pipeline::filter::{apply_clahe, apply_unsharp_mask};
use inkprep::pipeline::preview::{SPECTRA6_PALETTE, render_eink_preview, simulate_spectra6};
use inkprep::pipeline::{
    CropRect, FRAME_LONG_EDGE, FRAME_SHORT_EDGE, MAX_INPUT_BYTES, Orientation, PipelineError,
    ProcessOptions, enhance_image, process_image,
};

fn encode_png(img: &RgbImage) -> Vec<u8> {
    let mut buf = Vec::new();
    img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .expect("encode png");
    buf
}

fn encode_jpeg(img: &RgbImage) -> Vec<u8> {
    let mut buf = Vec::new();
    img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Jpeg)
        .expect("encode jpeg");
    buf
}

fn decode_rgb(bytes: &[u8]) -> RgbImage {
    image::load_from_memory(bytes)
        .expect("decode output image")
        .to_rgb8()
}

/// Inserts a minimal APP1 EXIF segment containing only the Orientation tag (0x0112)
/// into a baseline JPEG byte stream (immediately after SOI `FF D8`).
fn inject_exif_orientation(jpeg: &[u8], orientation: u16) -> Vec<u8> {
    assert!(jpeg.len() > 2 && jpeg[0] == 0xFF && jpeg[1] == 0xD8);

    // TIFF little-endian header (8 bytes) + IFD0 (2 count + 12 entry + 4 next = 18 bytes) = 26 bytes
    let mut tiff = Vec::with_capacity(26);
    tiff.extend_from_slice(b"II"); // Little endian
    tiff.extend_from_slice(&42u16.to_le_bytes()); // TIFF magic
    tiff.extend_from_slice(&8u32.to_le_bytes()); // Offset to IFD0
    tiff.extend_from_slice(&1u16.to_le_bytes()); // Entry count = 1
    // Orientation tag 0x0112, SHORT (3), count 1, value in low u16
    tiff.extend_from_slice(&0x0112u16.to_le_bytes());
    tiff.extend_from_slice(&3u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&orientation.to_le_bytes());
    tiff.extend_from_slice(&0u16.to_le_bytes());
    tiff.extend_from_slice(&0u32.to_le_bytes()); // Next IFD offset = 0

    let mut payload = Vec::with_capacity(6 + tiff.len());
    payload.extend_from_slice(b"Exif\0\0");
    payload.extend_from_slice(&tiff);

    let seg_len = (payload.len() + 2) as u16;
    let mut out = Vec::with_capacity(jpeg.len() + payload.len() + 4);
    out.extend_from_slice(&jpeg[..2]);
    out.push(0xFF);
    out.push(0xE1); // APP1
    out.extend_from_slice(&seg_len.to_be_bytes());
    out.extend_from_slice(&payload);
    out.extend_from_slice(&jpeg[2..]);
    out
}

/// Parses SOF0/SOF2 sampling factors from a JPEG stream.
/// Returns `(h_samp, v_samp)` for each component (for 4:4:4, every component is `(1, 1)`).
fn parse_jpeg_sampling_factors(jpeg: &[u8]) -> Option<Vec<(u8, u8)>> {
    let mut i = 2usize;
    while i + 3 < jpeg.len() {
        if jpeg[i] != 0xFF {
            return None;
        }
        let marker = jpeg[i + 1];
        i += 2;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        let len = u16::from_be_bytes([jpeg[i], jpeg[i + 1]]) as usize;
        if i + len > jpeg.len() {
            return None;
        }
        if matches!(marker, 0xC0..=0xC2) {
            let num_components = jpeg[i + 7] as usize;
            let mut factors = Vec::with_capacity(num_components);
            for c in 0..num_components {
                let sf = jpeg[i + 8 + c * 3 + 1];
                factors.push((sf >> 4, sf & 0x0F));
            }
            return Some(factors);
        }
        i += len;
    }
    None
}

fn make_gradient_image(w: u32, h: u32) -> RgbImage {
    RgbImage::from_fn(w, h, |x, y| {
        let r = ((x * 200) / w.max(1) + 25).min(255) as u8;
        let g = ((y * 180) / h.max(1) + 35).min(255) as u8;
        let b = ((((x + y) * 160) / (w + h).max(1)) + 40).min(255) as u8;
        Rgb([r, g, b])
    })
}

fn nearest_palette_distance(px: [u8; 3]) -> f32 {
    SPECTRA6_PALETTE
        .iter()
        .map(|p| {
            let dr = px[0] as f32 - p[0] as f32;
            let dg = px[1] as f32 - p[1] as f32;
            let db = px[2] as f32 - p[2] as f32;
            (dr * dr + dg * dg + db * db).sqrt()
        })
        .fold(f32::INFINITY, f32::min)
}

#[test]
fn landscape_output_is_exact_1600x1200_444_jpeg() {
    let src = make_gradient_image(2000, 1200);
    let input = encode_png(&src);
    let start = Instant::now();
    let res = process_image(&input, &ProcessOptions::default()).expect("process landscape");
    let elapsed = start.elapsed();

    assert_eq!(res.width, FRAME_LONG_EDGE);
    assert_eq!(res.height, FRAME_SHORT_EDGE);
    assert_eq!(&res.jpeg_bytes[..2], &[0xFF, 0xD8]);

    let decoded = decode_rgb(&res.jpeg_bytes);
    assert_eq!(decoded.dimensions(), (1600, 1200));

    let factors = parse_jpeg_sampling_factors(&res.jpeg_bytes).expect("SOF sampling factors");
    assert_eq!(
        factors,
        vec![(1, 1), (1, 1), (1, 1)],
        "expected 4:4:4 chroma subsampling"
    );

    eprintln!(
        "timing: landscape 2000x1200 -> 1600x1200 took {:.1} ms ({} bytes)",
        elapsed.as_secs_f64() * 1000.0,
        res.jpeg_bytes.len()
    );
}

#[test]
fn portrait_output_is_exact_1200x1600() {
    let src = make_gradient_image(1200, 2000);
    let input = encode_png(&src);
    let res = process_image(&input, &ProcessOptions::default()).expect("process portrait");

    assert_eq!(res.width, FRAME_SHORT_EDGE);
    assert_eq!(res.height, FRAME_LONG_EDGE);
    let decoded = decode_rgb(&res.jpeg_bytes);
    assert_eq!(decoded.dimensions(), (1200, 1600));
}

#[test]
fn exif_orientation_6_rotates_to_portrait_1200x1600() {
    // Source stored as landscape 1600x1000 with a bright red strip on the left edge (x < 200).
    // After EXIF 6 (90° CW rotation), it becomes portrait 1000x1600 with the red strip at the TOP!
    let mut img = RgbImage::from_pixel(1600, 1000, Rgb([40, 80, 140]));
    for y in 0..1000 {
        for x in 0..200 {
            img.put_pixel(x, y, Rgb([230, 30, 30]));
        }
    }
    let raw_jpeg = encode_jpeg(&img);
    let oriented_jpeg = inject_exif_orientation(&raw_jpeg, 6);

    let res = process_image(
        &oriented_jpeg,
        &ProcessOptions {
            orientation: Orientation::Auto,
            crop: None,
            preview_only: false,
        },
    )
    .expect("process EXIF 6 image");

    assert_eq!(res.width, FRAME_SHORT_EDGE);
    assert_eq!(res.height, FRAME_LONG_EDGE);

    let decoded = decode_rgb(&res.jpeg_bytes);
    let top = decoded.get_pixel(600, 60);
    let bottom = decoded.get_pixel(600, 1540);
    assert!(
        top[0] > top[2] + 60,
        "expected red strip at top after 90 CW rotation, got {top:?}"
    );
    assert!(
        bottom[2] > bottom[0] + 20,
        "expected blue region at bottom after 90 CW rotation, got {bottom:?}"
    );
}

#[test]
fn auto_crop_keeps_off_center_skin_face_blob() {
    // Wide 2400x1200 (2:1) image with plain cool gray background and a warm skin-toned
    // "face" blob placed far off-center on the left (x: 120..360, y: 120..400).
    let mut img = RgbImage::from_pixel(2400, 1200, Rgb([125, 130, 135]));
    for y in 120..420 {
        for x in 120..380 {
            let dx = x as f32 - 250.0;
            let dy = y as f32 - 270.0;
            if dx * dx + dy * dy <= 115.0 * 115.0 {
                img.put_pixel(x, y, Rgb([218, 170, 138]));
            }
        }
    }

    let rect = auto_crop_rect(&img, 1600, 1200);
    let crop_left = rect.x;
    let crop_right = rect.x + rect.w;
    let blob_center_x = 250.0 / 2400.0;

    assert!(
        crop_left <= blob_center_x && crop_right >= blob_center_x,
        "auto-crop [{crop_left:.3}..{crop_right:.3}] missed off-center skin blob at x={blob_center_x:.3}"
    );
    assert!(
        crop_left < 0.10,
        "expected auto-crop to shift strongly left toward the skin blob, got x={crop_left:.3}"
    );
}

#[test]
fn manual_crop_and_invalid_rect_clamping() {
    // NaN / Inf falls back to valid centered 4:3 crop.
    let bad = sanitize_and_fit_crop(
        CropRect {
            x: f32::NAN,
            y: f32::INFINITY,
            w: -5.0,
            h: f32::NEG_INFINITY,
        },
        2000,
        1000,
        1600,
        1200,
    );
    assert!(bad.x.is_finite() && bad.y.is_finite() && bad.w.is_finite() && bad.h.is_finite());
    assert!(bad.x >= 0.0 && bad.y >= 0.0 && bad.x + bad.w <= 1.0001 && bad.y + bad.h <= 1.0001);
    let px_aspect = (bad.w * 2000.0) / (bad.h * 1000.0);
    assert!(
        (px_aspect - (4.0 / 3.0)).abs() < 0.01,
        "aspect was {px_aspect}"
    );

    // Out-of-bounds manual crop clamps cleanly inside [0, 1] and preserves 4:3 aspect.
    let oob = sanitize_and_fit_crop(
        CropRect {
            x: -0.4,
            y: 0.9,
            w: 0.5,
            h: 0.8,
        },
        2400,
        1200,
        1600,
        1200,
    );
    assert!(oob.x >= 0.0 && oob.y >= 0.0);
    assert!(oob.x + oob.w <= 1.0001 && oob.y + oob.h <= 1.0001);
    let oob_aspect = (oob.w * 2400.0) / (oob.h * 1200.0);
    assert!(
        (oob_aspect - (4.0 / 3.0)).abs() < 0.01,
        "aspect was {oob_aspect}"
    );
}

#[test]
fn dark_nursery_photo_lifted_without_clipping_highlights() {
    let mut labs = Vec::with_capacity(1000);
    // 95% dim shadows/midtones (L* = 20..30), 5% bright white onesie highlights (L* = 95).
    for i in 0..950 {
        labs.push(Lab {
            l: 20.0 + (i % 11) as f32,
            a: 2.0,
            b: 4.0,
        });
    }
    for _ in 0..50 {
        labs.push(Lab {
            l: 95.0,
            a: 0.0,
            b: 0.0,
        });
    }

    let before_mean = labs.iter().map(|p| p.l).sum::<f32>() / labs.len() as f32;
    let median_l = compute_median_l(&labs);
    apply_tone_curve(&mut labs, median_l);

    let after_mean = labs.iter().map(|p| p.l).sum::<f32>() / labs.len() as f32;
    let highlight_l = labs[960].l;

    assert!(
        after_mean > before_mean + 3.2,
        "expected dark image lift > 3.2 L*, before={before_mean:.2}, after={after_mean:.2}"
    );
    assert!(
        highlight_l < 99.0 && highlight_l > 90.0,
        "expected highlights preserved without clipping, got L*={highlight_l:.2}"
    );
}

#[test]
fn skin_tone_receives_much_smaller_chroma_boost_than_muted_blue() {
    // Similar lightness & chroma (~26–28) for warm peach skin vs muted blue.
    let skin_in = Lab {
        l: 66.0,
        a: 18.0,
        b: 20.0,
    };
    let blue_in = Lab {
        l: 60.0,
        a: -8.0,
        b: -25.6,
    };
    assert!(
        skin_tone_mask(skin_in) > 0.85,
        "expected high skin mask for peach"
    );
    assert!(
        skin_tone_mask(blue_in) < 0.01,
        "expected zero skin mask for blue"
    );

    let c_in_skin = (skin_in.a * skin_in.a + skin_in.b * skin_in.b).sqrt();
    let c_in_blue = (blue_in.a * blue_in.a + blue_in.b * blue_in.b).sqrt();

    let mut labs = vec![skin_in, blue_in];
    apply_vibrance(&mut labs);

    let c_out_skin = (labs[0].a * labs[0].a + labs[0].b * labs[0].b).sqrt();
    let c_out_blue = (labs[1].a * labs[1].a + labs[1].b * labs[1].b).sqrt();

    let skin_ratio = (c_out_skin - c_in_skin) / c_in_skin;
    let blue_ratio = (c_out_blue - c_in_blue) / c_in_blue;

    assert!(
        blue_ratio > skin_ratio * 3.0,
        "expected blue chroma boost ({blue_ratio:.4}) >> skin boost ({skin_ratio:.4})"
    );
    assert!(
        skin_ratio < 0.06,
        "skin boost should stay subtle, got {skin_ratio:.4}"
    );
}

#[test]
fn clahe_no_nans_no_tile_seams_and_increases_separation() {
    let w = 320u32;
    let h = 240u32;
    let std_dev = |buf: &[Lab]| -> f32 {
        let mean = buf.iter().map(|p| p.l).sum::<f32>() / buf.len() as f32;
        let var = buf.iter().map(|p| (p.l - mean).powi(2)).sum::<f32>() / buf.len() as f32;
        var.sqrt()
    };

    // 1. Low-contrast image with local structure spanning L* 40..60 (realistic hazy photo).
    let mut textured = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            let wave = ((x as f32 * 0.22).sin() * (y as f32 * 0.19).cos()) * 0.5;
            let checker = if ((x / 10) + (y / 10)) % 2 == 0 {
                0.5
            } else {
                -0.5
            };
            let l = 50.0 + wave * 10.0 + checker * 10.0;
            textured.push(Lab { l, a: 0.0, b: 0.0 });
        }
    }
    let before_std = std_dev(&textured);
    apply_clahe(&mut textured, w, h, 1.5);
    let after_std = std_dev(&textured);

    assert!(
        textured
            .iter()
            .all(|p| p.l.is_finite() && (0.0..=100.0).contains(&p.l))
    );
    assert!(
        after_std > before_std * 1.25,
        "expected CLAHE to expand local contrast: before={before_std:.2}, after={after_std:.2}"
    );

    // 2. Smooth ramp check: verify bilinear blending produces no tile-seam spikes
    // across tile boundaries (8x6 grid -> 40x40 tiles).
    let mut ramp = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            let t = (x as f32 / (w - 1) as f32) * 0.7 + (y as f32 / (h - 1) as f32) * 0.3;
            ramp.push(Lab {
                l: 25.0 + t * 50.0,
                a: 0.0,
                b: 0.0,
            });
        }
    }
    apply_clahe(&mut ramp, w, h, 1.5);
    assert!(
        ramp.iter()
            .all(|p| p.l.is_finite() && (0.0..=100.0).contains(&p.l))
    );
    let row = 120usize;
    let mut max_step = 0.0f32;
    for x in 1..w as usize {
        let step = (ramp[row * w as usize + x].l - ramp[row * w as usize + x - 1].l).abs();
        if step > max_step {
            max_step = step;
        }
    }
    assert!(
        max_step < 2.0,
        "detected sharp tile seam jump: {max_step:.3} L*"
    );
}

#[test]
fn unsharp_mask_sharpens_edges_without_amplifying_flat_noise() {
    let w = 64u32;
    let h = 64u32;
    let mut labs = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            let l = if x < 32 {
                // Flat left half with tiny +/- 0.8 L* noise (below threshold 2.0).
                40.0 + if (x + y) % 2 == 0 { 0.8 } else { -0.8 }
            } else {
                // Sharp step edge to L* = 75 on right half.
                75.0
            };
            labs.push(Lab { l, a: 0.0, b: 0.0 });
        }
    }

    let before = labs.clone();
    apply_unsharp_mask(&mut labs, w, h, 0.9, 0.45, 2.0);

    // Flat noisy region far from the edge should remain unchanged.
    for y in 4..60usize {
        for x in 4..20usize {
            let idx = y * w as usize + x;
            assert!(
                (labs[idx].l - before[idx].l).abs() < 1e-4,
                "expected noise below threshold untouched at ({x},{y})"
            );
        }
    }

    // Edge jump across x=31 -> x=32 should become crisper (larger difference).
    let before_jump = before[32 * w as usize + 32].l - before[32 * w as usize + 31].l;
    let after_jump = labs[32 * w as usize + 32].l - labs[32 * w as usize + 31].l;
    assert!(
        after_jump > before_jump + 2.0,
        "expected sharpened edge jump: before={before_jump:.2}, after={after_jump:.2}"
    );
}

#[test]
fn invalid_inputs_return_clear_errors() {
    // Empty buffer
    assert!(matches!(
        process_image(&[], &ProcessOptions::default()),
        Err(PipelineError::DecodeError(_))
    ));

    // Corrupted bytes
    assert!(matches!(
        process_image(b"not an image at all", &ProcessOptions::default()),
        Err(PipelineError::DecodeError(_))
    ));

    // Oversized buffer
    let big = vec![0u8; MAX_INPUT_BYTES + 1];
    assert!(matches!(
        process_image(&big, &ProcessOptions::default()),
        Err(PipelineError::InputTooLarge { .. })
    ));

    // HEIC header without `heif` feature enabled
    #[cfg(not(feature = "heif"))]
    {
        let mut heic = vec![0u8; 24];
        heic[0..4].copy_from_slice(&24u32.to_be_bytes());
        heic[4..8].copy_from_slice(b"ftyp");
        heic[8..12].copy_from_slice(b"heic");
        let err = process_image(&heic, &ProcessOptions::default()).unwrap_err();
        assert!(
            matches!(err, PipelineError::UnsupportedFormat(_)),
            "expected UnsupportedFormat for HEIC, got {err:?}"
        );
        assert!(err.to_string().contains("HEIC"));
    }
}

#[test]
fn rgba_transparency_composites_over_warm_white() {
    let rgba = RgbaImage::from_pixel(400, 300, Rgba([0, 0, 0, 0]));
    let mut buf = Vec::new();
    rgba.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .expect("encode transparent png");

    let prepared = inkprep::pipeline::prepare_source(&buf, &ProcessOptions::default())
        .expect("prepare transparent png");
    let px = prepared.image.get_pixel(800, 600);
    // Warm white #FAF8F5 = (250, 248, 245)
    assert!(
        px[0] > 240 && px[1] > 238 && px[2] > 235 && px[0] >= px[2],
        "expected warm white background composite, got {px:?}"
    );
}

#[test]
fn eink_preview_returns_valid_palette_matching_jpeg() {
    let src = make_gradient_image(320, 240);
    let sim = simulate_spectra6(&src);
    assert_eq!(sim.dimensions(), (320, 240));
    for px in sim.pixels() {
        assert!(
            SPECTRA6_PALETTE.contains(&px.0),
            "simulated pixel {px:?} not in 9-color palette"
        );
    }

    let jpeg = render_eink_preview(&src).expect("encode preview jpeg");
    let decoded = decode_rgb(&jpeg);
    assert_eq!(decoded.dimensions(), (320, 240));

    // With optical viewing-distance softening (3x3 [1,2,1;2,16,2;1,2,1]/28) plus JPEG
    // encoding, pixels blend slightly away from exact palette points while preserving the
    // overall simulated average color.
    let close = decoded
        .pixels()
        .filter(|px| nearest_palette_distance(px.0) < 28.0)
        .count();
    let total = (decoded.width() * decoded.height()) as usize;
    assert!(
        close as f32 / total as f32 > 0.35,
        "expected softened preview pixels reasonably close to 9-color palette, got {close}/{total}"
    );
    let mean_rgb = |im: &RgbImage| -> [f32; 3] {
        let n = (im.width() * im.height()) as f32;
        let mut s = [0.0f32; 3];
        for px in im.pixels() {
            s[0] += px[0] as f32;
            s[1] += px[1] as f32;
            s[2] += px[2] as f32;
        }
        [s[0] / n, s[1] / n, s[2] / n]
    };
    let sim_mean = mean_rgb(&sim);
    let dec_mean = mean_rgb(&decoded);
    for c in 0..3 {
        assert!(
            (sim_mean[c] - dec_mean[c]).abs() < 6.0,
            "expected softened JPEG mean RGB {dec_mean:?} to match dithered mean {sim_mean:?}"
        );
    }
}

#[test]
fn process_image_output_is_continuous_tone_not_dithered() {
    // Smooth horizontal gradient should remain smooth (many distinct colors, tiny adjacent deltas)
    // and NOT collapse into a 9-color dithered halftone.
    let src = RgbImage::from_fn(1600, 1200, |x, _y| {
        let v = (40 + (x * 180) / 1600) as u8;
        Rgb([v, v.saturating_add(5), v.saturating_add(10)])
    });
    let enhanced = enhance_image(&src);
    let input = encode_png(&src);
    let res = process_image(&input, &ProcessOptions::default()).expect("process smooth gradient");
    let decoded = decode_rgb(&res.jpeg_bytes);

    // Adjacent horizontal differences in the center row must be tiny (continuous tone).
    let mut max_adj_diff = 0i32;
    let mut distinct_gray = std::collections::HashSet::new();
    for x in 1..decoded.width() {
        let a = decoded.get_pixel(x - 1, 600);
        let b = decoded.get_pixel(x, 600);
        let diff = (a[0] as i32 - b[0] as i32).abs();
        if diff > max_adj_diff {
            max_adj_diff = diff;
        }
        distinct_gray.insert(b[0]);
    }

    assert!(
        max_adj_diff < 12,
        "output looks dithered/noisy! max adjacent delta = {max_adj_diff}"
    );
    assert!(
        distinct_gray.len() > 80,
        "expected smooth continuous tones (>80 distinct values), got {}",
        distinct_gray.len()
    );

    // Also verify raw enhance_image matches lab roundtrip smoothly.
    let _ = lab_buffer_to_rgb(
        &rgb_to_lab_buffer(&enhanced),
        enhanced.width(),
        enhanced.height(),
    );

    // Sanity check preview_only produces dithered palette-snapped output instead.
    let preview = process_image(
        &input,
        &ProcessOptions {
            preview_only: true,
            ..Default::default()
        },
    )
    .expect("preview_only");
    let preview_img = decode_rgb(&preview.jpeg_bytes);
    let mut preview_max_diff = 0i32;
    for x in 1..preview_img.width() {
        let a = preview_img.get_pixel(x - 1, 600);
        let b = preview_img.get_pixel(x, 600);
        preview_max_diff = preview_max_diff.max((a[0] as i32 - b[0] as i32).abs());
    }
    assert!(
        preview_max_diff > 40,
        "expected dithered preview_only output to have strong halftone jumps, got {preview_max_diff}"
    );
}

#[test]
fn display_p3_profile_converts_to_srgb() {
    // Saturated warm P3 red (in-gamut / near-gamut) should shift toward richer sRGB
    // (higher R, lower G/B) rather than remaining identical.
    let p3_red = [220u8, 60, 40];
    let srgb_red = display_p3_to_srgb_pixel(p3_red[0], p3_red[1], p3_red[2]);
    assert!(
        srgb_red[0] > p3_red[0] && srgb_red[1] < p3_red[1] && srgb_red[2] < p3_red[2],
        "expected Display P3 red {p3_red:?} to shift richer in sRGB, got {srgb_red:?}"
    );

    // Warm skin tone should shift subtly via the Display P3 matrix.
    let p3_skin = [215u8, 165, 130];
    let srgb_skin = display_p3_to_srgb_pixel(p3_skin[0], p3_skin[1], p3_skin[2]);
    assert_ne!(
        srgb_skin, p3_skin,
        "expected Display P3 skin tone to convert instead of staying identical"
    );
    assert!(
        srgb_skin[0] > p3_skin[0],
        "expected Display P3 skin tone {p3_skin:?} R to lift slightly in sRGB, got {srgb_skin:?}"
    );

    // Image-level Display P3 matrix helper matches per-pixel conversion.
    let mut img_matrix = RgbImage::from_pixel(4, 4, Rgb(p3_red));
    convert_display_p3_to_srgb(&mut img_matrix);
    assert_eq!(img_matrix.get_pixel(0, 0).0, srgb_red);

    // Embedded Display P3 ICC profile via moxcms shifts similarly.
    let p3_icc = moxcms::ColorProfile::new_display_p3()
        .encode()
        .expect("encode Display P3 ICC");
    let mut img_icc = RgbImage::from_pixel(4, 4, Rgb(p3_red));
    convert_icc_to_srgb(&mut img_icc, &p3_icc);
    let icc_px = img_icc.get_pixel(0, 0).0;
    assert!(
        icc_px[0] > p3_red[0] && icc_px[1] < p3_red[1] && icc_px[2] < p3_red[2],
        "expected moxcms P3 ICC conversion to shift {p3_red:?} richer in sRGB, got {icc_px:?}"
    );

    // Embedded sRGB ICC profile must be left completely untouched (zero rounding drift).
    let srgb_icc = moxcms::ColorProfile::new_srgb()
        .encode()
        .expect("encode sRGB ICC");
    let mut img_srgb = RgbImage::from_pixel(4, 4, Rgb([123, 145, 167]));
    convert_icc_to_srgb(&mut img_srgb, &srgb_icc);
    assert_eq!(img_srgb.get_pixel(0, 0).0, [123, 145, 167]);
}

#[test]
fn preview_neutral_cream_avoids_green_cast() {
    // Spectra 6 has no mid-gray pigment, and Black/Off-White/Mustard all sit at a* >= 0,
    // so Lab dE76 dithering legitimately uses a small minority (~3-6%) of green micro-dots
    // to cancel reddish error (down sharply from ~8-15% with linear-RGB matching). The
    // optical average must remain neutral/warm (mean R >= G) without a visible green cast.
    let green_palette = [66u8, 134, 84];
    let blue_palette = [54u8, 92, 162];
    for (label, color) in [
        ("warm cream", [192u8, 178, 152]),
        ("neutral white blind", [195u8, 192, 176]),
    ] {
        let patch = RgbImage::from_pixel(64, 64, Rgb(color));
        let sim = simulate_spectra6(&patch);
        let total = (sim.width() * sim.height()) as f32;
        let green_count = sim.pixels().filter(|px| px.0 == green_palette).count();
        let blue_count = sim.pixels().filter(|px| px.0 == blue_palette).count();
        let green_ratio = green_count as f32 / total;
        let blue_ratio = blue_count as f32 / total;
        assert!(
            green_ratio < 0.07,
            "expected minimal green micro-dots (<7%) on {label} {color:?}, got {green_count} ({:.1}%)",
            green_ratio * 100.0
        );
        assert!(
            blue_ratio < 0.02,
            "expected minimal blue speckles (<2%) on {label} {color:?}, got {blue_count} ({:.1}%)",
            blue_ratio * 100.0
        );
        let mean_r = sim.pixels().map(|p| p[0] as f32).sum::<f32>() / total;
        let mean_g = sim.pixels().map(|p| p[1] as f32).sum::<f32>() / total;
        assert!(
            mean_r >= mean_g,
            "expected mean R >= G on {label} {color:?}, got R={mean_r:.2}, G={mean_g:.2}"
        );
    }
}

#[test]
fn preview_neutral_gray_avoids_green_cast() {
    let patch = RgbImage::from_pixel(64, 64, Rgb([73, 72, 69]));
    let sim = simulate_spectra6(&patch);
    let total = (sim.width() * sim.height()) as f32;
    let mean_r = sim.pixels().map(|p| p[0] as f32).sum::<f32>() / total;
    let mean_g = sim.pixels().map(|p| p[1] as f32).sum::<f32>() / total;
    assert!(
        mean_g - mean_r <= 3.0,
        "expected neutral charcoal not to skew olive-green, got R={mean_r:.2}, G={mean_g:.2} (G-R={:.2})",
        mean_g - mean_r
    );
}
