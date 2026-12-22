pub mod color;
pub mod crop;
pub mod decode;
pub mod filter;
pub mod preview;

use image::RgbImage;
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use thiserror::Error;

pub const FRAME_LONG_EDGE: u32 = 1600;
pub const FRAME_SHORT_EDGE: u32 = 1200;
pub const MAX_INPUT_BYTES: usize = 25 * 1024 * 1024;
pub const MAX_INPUT_PIXELS: u64 = 100_000_000;
pub const OUTPUT_JPEG_QUALITY: u8 = 94;
pub const PREVIEW_JPEG_QUALITY: u8 = 85;
pub const ORIGINAL_PREVIEW_JPEG_QUALITY: u8 = 88;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Orientation {
    #[default]
    Auto,
    Landscape,
    Portrait,
}

/// Normalized crop rectangle relative to the EXIF-oriented source image (`0.0..=1.0`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CropRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Debug, Clone, Default)]
pub struct ProcessOptions {
    pub orientation: Orientation,
    pub crop: Option<CropRect>,
    pub preview_only: bool,
}

#[derive(Debug, Clone)]
pub struct ProcessedImage {
    pub jpeg_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub crop: CropRect,
}

#[derive(Debug, Clone)]
pub struct PreparedSource {
    pub image: RgbImage,
    pub width: u32,
    pub height: u32,
    pub crop: CropRect,
}

#[derive(Debug, Error)]
pub enum PipelineError {
    #[error("input size {size} bytes exceeds maximum allowed {max} bytes")]
    InputTooLarge { size: usize, max: usize },

    #[error("image pixel count {pixels} exceeds maximum allowed {max}")]
    TooManyPixels { pixels: u64, max: u64 },

    #[error("unsupported format: {0}")]
    UnsupportedFormat(String),

    #[error("failed to decode image: {0}")]
    DecodeError(String),

    #[error("invalid image dimensions: {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },

    #[error("failed to resize image: {0}")]
    ResizeError(String),

    #[error("failed to encode JPEG: {0}")]
    EncodeError(String),
}

/// Decodes, EXIF-orients, crops, and resizes the input image to exact Aura Ink 10" dimensions
/// (`1600x1200` or `1200x1600`) without applying color enhancement or dithering.
pub fn prepare_source(
    input: &[u8],
    opts: &ProcessOptions,
) -> Result<PreparedSource, PipelineError> {
    let oriented = decode::decode_and_orient(input)?;
    let (dst_w, dst_h) =
        crop::resolve_target_size(oriented.width(), oriented.height(), opts.orientation);
    let crop_rect = match opts.crop {
        Some(manual) => {
            crop::sanitize_and_fit_crop(manual, oriented.width(), oriented.height(), dst_w, dst_h)
        }
        None => crop::auto_crop_rect(&oriented, dst_w, dst_h),
    };
    let resized = crop::crop_and_resize(&oriented, crop_rect, dst_w, dst_h)?;
    Ok(PreparedSource {
        width: resized.width(),
        height: resized.height(),
        image: resized,
        crop: crop_rect,
    })
}

/// Applies the continuous-tone Aura Ink 10" enhancement pipeline (never dithered):
/// bilateral denoise -> adaptive tone curve -> conservative CLAHE -> skin-tone-aware vibrance
/// -> thresholded unsharp mask.
pub fn enhance_image(src: &RgbImage) -> RgbImage {
    let (width, height) = (src.width(), src.height());
    let labs = color::rgb_to_lab_buffer(src);
    let median_l = color::compute_median_l(&labs);

    let mut work = filter::bilateral_denoise(&labs, width, height, median_l);
    color::apply_tone_curve(&mut work, median_l);
    filter::apply_clahe(&mut work, width, height, 1.5);
    color::apply_vibrance(&mut work);
    filter::apply_unsharp_mask(&mut work, width, height, 0.9, 0.45, 2.0);

    color::lab_buffer_to_rgb(&work, width, height)
}

/// Encodes an RGB image as a clean sRGB baseline JPEG with explicit 4:4:4 chroma subsampling
/// and no embedded metadata.
pub fn encode_jpeg_444(img: &RgbImage, quality: u8) -> Result<Vec<u8>, PipelineError> {
    let width = u16::try_from(img.width()).map_err(|_| PipelineError::InvalidDimensions {
        width: img.width(),
        height: img.height(),
    })?;
    let height = u16::try_from(img.height()).map_err(|_| PipelineError::InvalidDimensions {
        width: img.width(),
        height: img.height(),
    })?;

    let mut buf = Vec::with_capacity((img.width() * img.height() / 2) as usize);
    let mut encoder = Encoder::new(&mut buf, quality);
    encoder.set_sampling_factor(SamplingFactor::R_4_4_4);
    encoder
        .encode(img.as_raw(), width, height, ColorType::Rgb)
        .map_err(|e| PipelineError::EncodeError(e.to_string()))?;
    Ok(buf)
}

/// Full Aura Ink 10" image-processing pipeline entry point.
///
/// When `opts.preview_only` is `false`, the output JPEG is continuous-tone (NOT dithered)
/// at quality 94 with 4:4:4 chroma subsampling.
/// When `opts.preview_only` is `true`, returns the display-only 9-color Spectra 6 preview JPEG.
pub fn process_image(input: &[u8], opts: &ProcessOptions) -> Result<ProcessedImage, PipelineError> {
    let prepared = prepare_source(input, opts)?;
    let enhanced = enhance_image(&prepared.image);
    let jpeg_bytes = if opts.preview_only {
        preview::render_eink_preview(&enhanced)?
    } else {
        encode_jpeg_444(&enhanced, OUTPUT_JPEG_QUALITY)?
    };
    Ok(ProcessedImage {
        jpeg_bytes,
        width: prepared.width,
        height: prepared.height,
        crop: prepared.crop,
    })
}

/// Decodes and EXIF-orients the input image without cropping or color/tone edits,
/// downscaling only when the longest edge exceeds `FRAME_LONG_EDGE`, and encodes as
/// sRGB 4:4:4 JPEG for browser fallback display.
pub fn render_original_preview(input: &[u8]) -> Result<ProcessedImage, PipelineError> {
    let oriented = decode::decode_and_orient(input)?;
    let (src_w, src_h) = oriented.dimensions();
    let max_edge = src_w.max(src_h);
    let img = if max_edge > FRAME_LONG_EDGE {
        let scale = FRAME_LONG_EDGE as f64 / max_edge as f64;
        let (dst_w, dst_h) = if src_w >= src_h {
            (
                FRAME_LONG_EDGE,
                ((src_h as f64 * scale).round() as u32).max(1),
            )
        } else {
            (
                ((src_w as f64 * scale).round() as u32).max(1),
                FRAME_LONG_EDGE,
            )
        };
        crop::resize_rgb(oriented, dst_w, dst_h)?
    } else {
        oriented
    };
    let width = img.width();
    let height = img.height();
    let jpeg_bytes = encode_jpeg_444(&img, ORIGINAL_PREVIEW_JPEG_QUALITY)?;
    Ok(ProcessedImage {
        jpeg_bytes,
        width,
        height,
        crop: CropRect {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
        },
    })
}
