use std::io::Cursor;

use exif::{In, Reader, Tag};
use image::{DynamicImage, ImageDecoder, ImageReader, Limits, RgbImage, imageops};

use super::{MAX_INPUT_BYTES, MAX_INPUT_PIXELS, PipelineError, color};

const MAX_DIMENSION: u32 = 20_000;
const MAX_ALLOC_BYTES: u64 = 512 * 1024 * 1024;

/// Warm paper white (`#FAF8F5`) used for compositing alpha channels.
const WARM_WHITE: [f32; 3] = [250.0, 248.0, 245.0];

const HEIF_BRANDS: &[&[u8; 4]] = &[b"heic", b"heix", b"hevc", b"hevx", b"mif1", b"msf1"];

/// Checks ISO BMFF magic bytes for HEIC/HEIF container brands.
pub fn is_heif(input: &[u8]) -> bool {
    if input.len() < 12 || &input[4..8] != b"ftyp" {
        return false;
    }
    let major = &input[8..12];
    if HEIF_BRANDS.iter().any(|b| *b == major) {
        return true;
    }
    let box_size = u32::from_be_bytes([input[0], input[1], input[2], input[3]]) as usize;
    let scan_end = box_size.clamp(12, 64).min(input.len());
    let mut offset = 16;
    while offset + 4 <= scan_end {
        let brand = &input[offset..offset + 4];
        if HEIF_BRANDS.iter().any(|b| *b == brand) {
            return true;
        }
        offset += 4;
    }
    false
}

/// Decodes input image bytes, enforces byte/pixel limits, composites transparency over
/// warm white (`#FAF8F5`), and applies EXIF orientation (1–8). Metadata is stripped.
pub fn decode_and_orient(input: &[u8]) -> Result<RgbImage, PipelineError> {
    if input.is_empty() {
        return Err(PipelineError::DecodeError("input buffer is empty".into()));
    }
    if input.len() > MAX_INPUT_BYTES {
        return Err(PipelineError::InputTooLarge {
            size: input.len(),
            max: MAX_INPUT_BYTES,
        });
    }

    if is_heif(input) {
        return decode_heif(input);
    }

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(MAX_ALLOC_BYTES);

    let mut dim_reader = ImageReader::new(Cursor::new(input))
        .with_guessed_format()
        .map_err(|e| PipelineError::DecodeError(e.to_string()))?;
    dim_reader.limits(limits.clone());

    let (w, h) = dim_reader
        .into_dimensions()
        .map_err(|e| PipelineError::DecodeError(e.to_string()))?;
    validate_dimensions(w, h)?;

    let mut reader = ImageReader::new(Cursor::new(input))
        .with_guessed_format()
        .map_err(|e| PipelineError::DecodeError(e.to_string()))?;
    reader.limits(limits);

    let mut decoder = reader
        .into_decoder()
        .map_err(|e| PipelineError::DecodeError(e.to_string()))?;
    let icc_profile = decoder.icc_profile().ok().flatten();
    let dyn_img = DynamicImage::from_decoder(decoder)
        .map_err(|e| PipelineError::DecodeError(e.to_string()))?;

    let orientation = read_exif_orientation(input);
    let mut rgb = to_rgb_over_warm_white(dyn_img);
    if let Some(icc) = icc_profile {
        color::convert_icc_to_srgb(&mut rgb, &icc);
    }
    Ok(apply_exif_orientation(rgb, orientation))
}

fn validate_dimensions(width: u32, height: u32) -> Result<(), PipelineError> {
    if width == 0 || height == 0 {
        return Err(PipelineError::InvalidDimensions { width, height });
    }
    let pixels = (width as u64).saturating_mul(height as u64);
    if pixels > MAX_INPUT_PIXELS {
        return Err(PipelineError::TooManyPixels {
            pixels,
            max: MAX_INPUT_PIXELS,
        });
    }
    Ok(())
}

#[cfg(feature = "heif")]
fn decode_heif(input: &[u8]) -> Result<RgbImage, PipelineError> {
    use libheif_rs::{
        ColorPrimaries, ColorProfile, ColorSpace, HeifContext, LibHeif, RgbChroma,
        color_profile_types,
    };

    let ctx = HeifContext::read_from_bytes(input)
        .map_err(|e| PipelineError::DecodeError(e.to_string()))?;
    let handle = ctx
        .primary_image_handle()
        .map_err(|e| PipelineError::DecodeError(e.to_string()))?;
    validate_dimensions(handle.width(), handle.height())?;

    let has_alpha = handle.has_alpha_channel();
    let chroma = if has_alpha {
        RgbChroma::Rgba
    } else {
        RgbChroma::Rgb
    };
    let channels = if has_alpha { 4usize } else { 3usize };

    let lib_heif = LibHeif::new();
    let image = lib_heif
        .decode(&handle, ColorSpace::Rgb(chroma), None)
        .map_err(|e| PipelineError::DecodeError(e.to_string()))?;

    let planes = image.planes();
    let interleaved = planes.interleaved.ok_or_else(|| {
        PipelineError::DecodeError("HEIC image missing interleaved RGB plane".into())
    })?;
    let w = interleaved.width;
    let h = interleaved.height;
    validate_dimensions(w, h)?;

    let stride = interleaved.stride;
    let data = interleaved.data;
    let row_bytes = (w as usize)
        .checked_mul(channels)
        .ok_or_else(|| PipelineError::DecodeError("HEIC row size overflow".into()))?;
    if stride < row_bytes {
        return Err(PipelineError::DecodeError(
            "HEIC plane stride smaller than row width".into(),
        ));
    }
    let total_bytes = row_bytes
        .checked_mul(h as usize)
        .ok_or_else(|| PipelineError::DecodeError("HEIC buffer size overflow".into()))?;
    let mut out = Vec::with_capacity(total_bytes);
    for y in 0..(h as usize) {
        let start = y
            .checked_mul(stride)
            .ok_or_else(|| PipelineError::DecodeError("HEIC plane offset overflow".into()))?;
        let end = start
            .checked_add(row_bytes)
            .ok_or_else(|| PipelineError::DecodeError("HEIC plane offset overflow".into()))?;
        if end > data.len() {
            return Err(PipelineError::DecodeError(
                "truncated HEIC plane data".into(),
            ));
        }
        out.extend_from_slice(&data[start..end]);
    }
    let mut rgb = if has_alpha {
        let rgba = image::RgbaImage::from_raw(w, h, out).ok_or_else(|| {
            PipelineError::DecodeError("failed to construct RGBA image from HEIC".into())
        })?;
        to_rgb_over_warm_white(DynamicImage::ImageRgba8(rgba))
    } else {
        RgbImage::from_raw(w, h, out).ok_or_else(|| {
            PipelineError::DecodeError("failed to construct RGB image from HEIC".into())
        })?
    };

    let mut handled_icc = false;
    if let Some(raw) = handle.color_profile_raw() {
        let typ = raw.profile_type();
        if (typ == color_profile_types::R_ICC || typ == color_profile_types::PROF)
            && !raw.data.is_empty()
        {
            color::convert_icc_to_srgb(&mut rgb, &raw.data);
            handled_icc = true;
        }
    }
    if !handled_icc {
        if let Some(nclx) = handle.color_profile_nclx() {
            if matches!(
                nclx.color_primaries(),
                ColorPrimaries::SMPTE_EG_432_1 | ColorPrimaries::SMPTE_RP_431_2
            ) {
                color::convert_display_p3_to_srgb(&mut rgb);
            }
        }
    }

    Ok(rgb)
}

#[cfg(not(feature = "heif"))]
fn decode_heif(_input: &[u8]) -> Result<RgbImage, PipelineError> {
    Err(PipelineError::UnsupportedFormat(
        "HEIC decoding is not enabled in this build; please upload a JPEG/PNG or select from iOS Photos".into(),
    ))
}

fn read_exif_orientation(input: &[u8]) -> u32 {
    let mut cursor = Cursor::new(input);
    let Ok(exif) = Reader::new().read_from_container(&mut cursor) else {
        return 1;
    };
    exif.get_field(Tag::Orientation, In::PRIMARY)
        .and_then(|field| field.value.get_uint(0))
        .unwrap_or(1)
}

fn to_rgb_over_warm_white(img: DynamicImage) -> RgbImage {
    if !img.color().has_alpha() {
        return img.to_rgb8();
    }
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = RgbImage::new(w, h);
    for (dst, src) in out
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(rgba.as_chunks::<4>().0.iter())
    {
        let a = src[3] as f32 / 255.0;
        let inv_a = 1.0 - a;
        dst[0] = (src[0] as f32 * a + WARM_WHITE[0] * inv_a)
            .round()
            .clamp(0.0, 255.0) as u8;
        dst[1] = (src[1] as f32 * a + WARM_WHITE[1] * inv_a)
            .round()
            .clamp(0.0, 255.0) as u8;
        dst[2] = (src[2] as f32 * a + WARM_WHITE[2] * inv_a)
            .round()
            .clamp(0.0, 255.0) as u8;
    }
    out
}

fn apply_exif_orientation(img: RgbImage, orientation: u32) -> RgbImage {
    match orientation {
        2 => imageops::flip_horizontal(&img),
        3 => imageops::rotate180(&img),
        4 => imageops::flip_vertical(&img),
        5 => imageops::flip_horizontal(&imageops::rotate90(&img)),
        6 => imageops::rotate90(&img),
        7 => imageops::flip_horizontal(&imageops::rotate270(&img)),
        8 => imageops::rotate270(&img),
        _ => img,
    }
}
