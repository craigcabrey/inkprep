---
date: 2026-12-22
tags: [inkprep, rust, image-processing, e-ink, aura-ink, design]
status: active
---

# `inkprep` Design Spec — Aura Ink 10" Photo Preparation Service

## 1. Purpose & Target Hardware

`inkprep` is a stateless, self-hosted Rust web service that prepares photos (especially indoor baby/family photos) for optimal display on the **Aura Ink 10"** digital photo frame.

- **Display**: 10" E Ink Spectra 6 (color e-paper)
- **Resolution**: `1600x1200` (landscape) or `1200x1600` (portrait), exact **4:3** / **3:4** aspect ratio, **200 PPI**
- **Pigment system**: 9-color Spectra 6 palette — Black, White, Red, Yellow, Blue, Green, plus Aura/E Ink proprietary Off-White, Mustard Yellow, and Orange.

## 2. Core Pipeline Constraint: No Pre-Dithering

> **Never pre-dither the output JPEG.**
> The Aura companion app applies its own error-diffusion / halftoning pipeline tailored to the frame's 9-color waveform when photos are uploaded. Pre-dithering the file before upload produces severe **double-dithering** artifacts (grainy cross-hatching, blotchy skin tones, crushed shadows).

The output of `process_image` is always a **continuous-tone sRGB JPEG** (quality 94, 4:4:4 chroma subsampling, metadata stripped). The simulated 9-color Spectra 6 Floyd-Steinberg preview (`preview::render_eink_preview`) is strictly **display-only** for the UI's E-Ink Preview toggle.

## 3. Image-Processing Pipeline

All stages operate in memory on bounded pixel buffers (no disk persistence).

1. **Decode, Limits & EXIF Auto-Orient (`pipeline::decode`)**
   - Enforce `MAX_INPUT_BYTES = 25 MiB` and `MAX_INPUT_PIXELS = 100 MP`.
   - Detect ISO BMFF HEIC/HEIF magic bytes (`ftyp` + `heic`/`heix`/`hevc`/`hevx`/`mif1`/`msf1`).
     - When compiled with `--features heif`, decode via `libheif-rs`.
     - Otherwise return a clear `PipelineError::UnsupportedFormat` message guiding the user to upload JPEG/PNG or select from iOS Photos.
   - Decode JPEG, PNG, WebP, TIFF, and BMP via `image::ImageReader` with explicit `Limits` (`max_image_width`, `max_image_height`, `max_alloc`) to guard against decompression bombs.
   - Parse EXIF Orientation tag (1–8) using `kamadak-exif` and apply exact transpose/flip/rotation.
   - Composite alpha channels over warm paper white (`#FAF8F5`) rather than black.
   - Discard all metadata by retaining only raw `RgbImage` pixels.

2. **Orientation & Smart / Manual Crop (`pipeline::crop`)**
   - Resolve target orientation:
     - `Orientation::Landscape` -> `4:3` (`1600x1200`)
     - `Orientation::Portrait` -> `3:4` (`1200x1600`)
     - `Orientation::Auto` -> landscape if `width >= height`, else portrait.
   - **Manual crop**: sanitize NaN/Inf, clamp normalized `[0, 1]` coordinates, and fit/expand to the exact target aspect ratio inside source bounds so output is never stretched.
   - **Auto crop** (when `crop` is `None`):
     - Downsample to a ~160px-wide working buffer for deterministic speed.
     - Score each pixel using a weighted saliency map combining:
       - Sobel luminance edge/gradient magnitude
       - Soft YCbCr skin-tone likelihood (`77 <= Cb <= 127`, `133 <= Cr <= 173` Gaussian falloff)
       - Gentle center bias so empty corners/walls do not yank the framing
     - Use a summed-area table (integral image) to slide the exact target-aspect window over the working buffer and select the window maximizing total weighted saliency.
   - Return normalized `CropRect` relative to the EXIF-oriented source image.

3. **Lanczos3 Resize (`pipeline::crop`)**
   - Resize the cropped region to exact `1600x1200` or `1200x1600` using `fast_image_resize` with `FilterType::Lanczos3`.

4. **Edge-Preserving Bilateral Denoise (`pipeline::filter`)**
   - Convert to CIE Lab (D65).
   - Run a fast 5x5 spatial+range bilateral filter over `L*` (with light chroma smoothing on `a*`/`b*`).
   - Range sigma adapts gently to image median luminance so dim indoor shots receive smoother skin/shadow denoising while eyes, eyelashes, and hair remain crisp.

5. **Tone Curve & Shadow/Highlight Control (`pipeline::color`)**
   - Adaptive gentle exposure lift driven by median `L*` (stronger for dark indoor shots, conservatively capped for bright daylight).
   - Smooth shadow recovery curve for `L*` in `[0, 45]`.
   - Soft highlight roll-off protecting `L*` in `[80, 100]` from clipping white clothing and foreheads.
   - Gentle midtone S-curve centered at `L* = 52` for tonal separation on reflective e-paper.

6. **Conservative CLAHE (`pipeline::filter`)**
   - Run Contrast Limited Adaptive Histogram Equalization on `L*` using an 8x6 (landscape) or 6x8 (portrait) tile grid.
   - Clip limit `~1.5` to prevent amplifying sensor noise or introducing halos.
   - Bilinearly interpolate between neighboring tile CDFs so no tile seams appear.

7. **Skin-Tone-Aware Vibrance (`pipeline::color`)**
   - Convert `a*`, `b*` chroma and hue angle `h`.
   - Build a smooth skin-tone mask (`0.0..=1.0`) centered on warm peach/rosy hues (`~35°–65°`, `a* > 3`, `b* > 6`, moderate chroma `C*` `10..55`, `L*` `25..92`).
   - Non-skin muted colors receive a moderate vibrance boost (`~+22%` scaled by `1 - C*/100`).
   - Inside the skin mask, attenuate chroma boost to `~+4%` and subtly nudge excessive yellow/mustard bias (high `b*/a*`) toward natural rosy warmth to avoid orange/mustard casts on Spectra 6.

8. **Thresholded Unsharp Mask (`pipeline::filter`)**
   - Apply a subtle unsharp mask on `L*` (radius `~0.9`, amount `0.45`, threshold `2.0` `L*` units).
   - Keeps flat skin regions smooth while adding crispness to eyes, fabric, and edges.

9. **sRGB JPEG Encode (`pipeline`)**
   - Convert CIE Lab -> linear RGB -> sRGB with smooth clamping (no NaNs or wrap-around).
   - Encode via pure-Rust `jpeg-encoder` at **quality 94** with explicit **`SamplingFactor::R_4_4_4`** chroma subsampling.
   - Zero EXIF/IPTC/XMP/ICC bloat; clean sRGB baseline JPEG.

10. **Display-Only Spectra 6 Preview (`pipeline::preview`)**
    - Separate helper that maps the prepared continuous-tone image onto a muted, paper-reflective 9-color Spectra 6 palette using Floyd-Steinberg error diffusion in linear RGB.
    - Encoded as JPEG (quality 85, 4:4:4) solely for UI comparison (`Before` / `After` / `E-Ink Preview`).

## 4. Service Architecture

- Single Rust binary (`axum` + `tokio`), zero database, zero disk persistence.
- Embedded mobile-first web UI:
  - Single-photo primary flow with multi-file queue.
  - Client-side store-only ZIP download for batch outputs.
  - Optional interactive drag/zoom crop drawer outputting normalized `CropRect`.
  - `Before` / `After` / `E-Ink Preview` toggle.
- Dual listeners:
  - `:8080` — application HTTP traffic & API.
  - `:8081` — unauthenticated health/readiness probes (`/healthz`, `/readyz`).
- Backpressure & safety:
  - Concurrency semaphore capping simultaneous decodes/transforms.
  - Strict body-size (`25 MiB`) and pixel-count (`100 MP`) guards.

## 5. Deployment & Security

- **CI/CD**: GitHub Actions building multi-arch (`linux/amd64`, `linux/arm64`) images pushed to `ghcr.io/craigcabrey/inkprep`.
- **Kubernetes**: Salina k3s via `cluster-config` Argo CD using `app-template` `5.4.0`.
- **Ingress**: `external` Traefik v3 class routing `https://ink.craigcabrey.com`.
- **Authentication**: Cloudflare Access fronting the hostname, plus fail-closed `Cf-Access-Jwt-Assertion` JWT verification (JWKS cache + `AUD` + issuer + expiry validation) inside `axum`.
