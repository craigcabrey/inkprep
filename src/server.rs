use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{DefaultBodyLimit, Multipart, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Semaphore;
use tower_http::compression::CompressionLayer;
use tower_http::trace::TraceLayer;
use tracing::error;

use crate::auth::{self, AuthState};
use crate::pipeline::{self, CropRect, Orientation, PipelineError, ProcessOptions};

const INDEX_HTML: &str = include_str!("../static/index.html");
const APP_JS: &str = include_str!("../static/app.js");
const STYLE_CSS: &str = include_str!("../static/style.css");
const FAVICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect width="64" height="64" rx="14" fill="#B95A3A"/><rect x="11" y="14" width="42" height="36" rx="4" fill="#FFFCF7"/><rect x="16" y="19" width="32" height="26" rx="2" fill="#E5DDD0"/><circle cx="25" cy="28" r="3.5" fill="#B95A3A"/><path d="M16 42l10-10 7 7 6-5 9 8v3H16z" fill="#6E665C"/></svg>"##;

const CSP_VALUE: &str = "default-src 'self'; img-src 'self' blob: data:; style-src 'self'; script-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";

const MULTIPART_OVERHEAD_BYTES: usize = 1024 * 1024;
const MAX_FILENAME_STEM_LEN: usize = 64;

#[derive(Clone)]
pub struct AppState {
    pub auth: Arc<AuthState>,
    pub semaphore: Arc<Semaphore>,
    pub max_input_bytes: usize,
}

impl AppState {
    pub fn new(auth: Arc<AuthState>, max_concurrency: usize) -> Self {
        Self {
            auth,
            semaphore: Arc::new(Semaphore::new(max_concurrency.max(1))),
            max_input_bytes: pipeline::MAX_INPUT_BYTES,
        }
    }
}

pub fn build_app_router(state: AppState) -> Router {
    let auth_state = state.auth.clone();
    let body_limit = state
        .max_input_bytes
        .saturating_add(MULTIPART_OVERHEAD_BYTES);

    Router::new()
        .route("/", get(serve_index))
        .route("/app.js", get(serve_js))
        .route("/style.css", get(serve_css))
        .route("/favicon.svg", get(serve_favicon))
        .route("/api/process", post(handle_process))
        .route("/api/preview", post(handle_preview))
        .route("/api/original", post(handle_original))
        .layer(DefaultBodyLimit::max(body_limit))
        .layer(middleware::from_fn_with_state(
            auth_state,
            auth::require_cf_access,
        ))
        .layer(middleware::from_fn(security_headers))
        .layer(CompressionLayer::new())
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

pub fn build_health_router() -> Router {
    Router::new()
        .route("/healthz", get(|| async { (StatusCode::OK, "ok") }))
        .route("/readyz", get(|| async { (StatusCode::OK, "ok") }))
}

async fn security_headers(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP_VALUE),
    );
    resp
}

async fn serve_index() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        INDEX_HTML,
    )
        .into_response()
}

async fn serve_js() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "private, max-age=300"),
        ],
        APP_JS,
    )
        .into_response()
}

async fn serve_css() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "private, max-age=300"),
        ],
        STYLE_CSS,
    )
        .into_response()
}

async fn serve_favicon() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "private, max-age=86400"),
        ],
        FAVICON_SVG,
    )
        .into_response()
}

async fn handle_process(State(state): State<AppState>, multipart: Multipart) -> Response {
    let parsed = match parse_multipart(multipart, state.max_input_bytes).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let _permit = match state.semaphore.clone().acquire_owned().await {
        Ok(p) => p,
        Err(_) => {
            return json_error(StatusCode::SERVICE_UNAVAILABLE, "Server is shutting down.");
        }
    };

    let opts = parsed.opts;
    let bytes = parsed.bytes;
    let result = tokio::task::spawn_blocking(move || pipeline::process_image(&bytes, &opts)).await;

    let processed = match result {
        Ok(Ok(img)) => img,
        Ok(Err(err)) => return pipeline_error_response(err),
        Err(join_err) => {
            error!(error = %join_err, "image processing task failed");
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to process image.",
            );
        }
    };

    jpeg_response(
        processed.jpeg_bytes,
        processed.width,
        processed.height,
        processed.crop,
        Some(&parsed.filename_stem),
    )
}

async fn handle_preview(State(state): State<AppState>, multipart: Multipart) -> Response {
    let parsed = match parse_multipart(multipart, state.max_input_bytes).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let _permit = match state.semaphore.clone().acquire_owned().await {
        Ok(p) => p,
        Err(_) => {
            return json_error(StatusCode::SERVICE_UNAVAILABLE, "Server is shutting down.");
        }
    };

    let opts = parsed.opts;
    let bytes = parsed.bytes;
    let result = tokio::task::spawn_blocking(move || {
        let prepared = pipeline::prepare_source(&bytes, &opts)?;
        let enhanced = pipeline::enhance_image(&prepared.image);
        let jpeg_bytes = pipeline::preview::render_eink_preview(&enhanced)?;
        Ok::<_, PipelineError>((jpeg_bytes, prepared.width, prepared.height, prepared.crop))
    })
    .await;

    let (jpeg_bytes, width, height, crop) = match result {
        Ok(Ok(out)) => out,
        Ok(Err(err)) => return pipeline_error_response(err),
        Err(join_err) => {
            error!(error = %join_err, "preview rendering task failed");
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to render preview.",
            );
        }
    };

    jpeg_response(jpeg_bytes, width, height, crop, None)
}

async fn handle_original(State(state): State<AppState>, multipart: Multipart) -> Response {
    let parsed = match parse_multipart_fields(multipart, state.max_input_bytes, false).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let _permit = match state.semaphore.clone().acquire_owned().await {
        Ok(p) => p,
        Err(_) => {
            return json_error(StatusCode::SERVICE_UNAVAILABLE, "Server is shutting down.");
        }
    };

    let bytes = parsed.bytes;
    let result =
        tokio::task::spawn_blocking(move || pipeline::render_original_preview(&bytes)).await;

    let rendered = match result {
        Ok(Ok(img)) => img,
        Ok(Err(err)) => return pipeline_error_response(err),
        Err(join_err) => {
            error!(error = %join_err, "original preview rendering task failed");
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to render original photo preview.",
            );
        }
    };

    jpeg_response(
        rendered.jpeg_bytes,
        rendered.width,
        rendered.height,
        rendered.crop,
        None,
    )
}

struct ParsedUpload {
    bytes: Vec<u8>,
    filename_stem: String,
    opts: ProcessOptions,
}

async fn parse_multipart(
    multipart: Multipart,
    max_input_bytes: usize,
) -> Result<ParsedUpload, Response> {
    parse_multipart_fields(multipart, max_input_bytes, true).await
}

async fn parse_multipart_fields(
    mut multipart: Multipart,
    max_input_bytes: usize,
    parse_opts: bool,
) -> Result<ParsedUpload, Response> {
    let mut image_bytes: Option<Vec<u8>> = None;
    let mut filename_stem = "photo".to_owned();
    let mut orientation = Orientation::Auto;
    let mut crop: Option<CropRect> = None;

    while let Some(field) = multipart.next_field().await.map_err(|err| {
        let status = err.status();
        let message = if status == StatusCode::PAYLOAD_TOO_LARGE {
            "This photo is larger than the 25 MB limit.".to_owned()
        } else {
            format!("Invalid multipart upload: {err}")
        };
        json_error(status, &message)
    })? {
        let name = field.name().unwrap_or_default().to_owned();
        match name.as_str() {
            "image" => {
                if let Some(fname) = field.file_name() {
                    filename_stem = sanitize_filename_stem(fname);
                }
                let data = field.bytes().await.map_err(|err| {
                    let status = err.status();
                    let message = if status == StatusCode::PAYLOAD_TOO_LARGE {
                        "This photo is larger than the 25 MB limit.".to_owned()
                    } else {
                        format!("Failed to read uploaded image: {err}")
                    };
                    json_error(status, &message)
                })?;
                if data.len() > max_input_bytes {
                    return Err(json_error(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "This photo is larger than the 25 MB limit.",
                    ));
                }
                image_bytes = Some(data.to_vec());
            }
            "orientation" if parse_opts => {
                let text = field
                    .text()
                    .await
                    .map_err(|err| json_error(StatusCode::BAD_REQUEST, &err.to_string()))?;
                orientation = parse_orientation(&text)?;
            }
            "crop" if parse_opts => {
                let text = field
                    .text()
                    .await
                    .map_err(|err| json_error(StatusCode::BAD_REQUEST, &err.to_string()))?;
                crop = parse_crop(&text)?;
            }
            _ => {
                // Ignore unknown or unneeded fields gracefully.
            }
        }
    }

    let bytes = match image_bytes {
        Some(b) if !b.is_empty() => b,
        _ => return Err(json_error(StatusCode::BAD_REQUEST, "Missing image file.")),
    };

    Ok(ParsedUpload {
        bytes,
        filename_stem,
        opts: ProcessOptions {
            orientation,
            crop,
            preview_only: false,
        },
    })
}

fn parse_orientation(raw: &str) -> Result<Orientation, Response> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Ok(Orientation::Auto),
        "landscape" => Ok(Orientation::Landscape),
        "portrait" => Ok(Orientation::Portrait),
        _ => Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid orientation. Use auto, landscape, or portrait.",
        )),
    }
}

#[derive(Deserialize)]
struct CropJson {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

fn parse_crop(raw: &str) -> Result<Option<CropRect>, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let rect = if trimmed.starts_with('{') {
        let parsed: CropJson = serde_json::from_str(trimmed).map_err(|_| {
            json_error(
                StatusCode::BAD_REQUEST,
                "Invalid crop JSON. Expected {\"x\":..,\"y\":..,\"w\":..,\"h\":..}.",
            )
        })?;
        CropRect {
            x: parsed.x,
            y: parsed.y,
            w: parsed.w,
            h: parsed.h,
        }
    } else {
        let parts: Vec<&str> = trimmed.split(',').collect();
        if parts.len() != 4 {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "Invalid crop format. Expected x,y,w,h or JSON object.",
            ));
        }
        let nums: Result<Vec<f32>, _> = parts.iter().map(|p| p.trim().parse::<f32>()).collect();
        let nums = nums.map_err(|_| {
            json_error(
                StatusCode::BAD_REQUEST,
                "Invalid crop numbers. Expected finite decimals.",
            )
        })?;
        CropRect {
            x: nums[0],
            y: nums[1],
            w: nums[2],
            h: nums[3],
        }
    };

    if !(rect.x.is_finite()
        && rect.y.is_finite()
        && rect.w.is_finite()
        && rect.h.is_finite()
        && rect.w > 0.0
        && rect.h > 0.0)
    {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid crop values. Dimensions must be positive finite numbers.",
        ));
    }

    Ok(Some(rect))
}

fn sanitize_filename_stem(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("photo").trim();

    let stem = match base.rfind('.') {
        Some(idx) if idx > 0 => &base[..idx],
        _ => base,
    };

    let mut out = String::with_capacity(stem.len().min(MAX_FILENAME_STEM_LEN));
    let mut prev_dash = false;
    for ch in stem.chars() {
        if out.len() >= MAX_FILENAME_STEM_LEN {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
            prev_dash = false;
        } else if (ch == '-' || ch == ' ' || ch == '.') && !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }

    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "photo".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn jpeg_response(
    bytes: Vec<u8>,
    width: u32,
    height: u32,
    crop: CropRect,
    filename_stem: Option<&str>,
) -> Response {
    let mut resp = (StatusCode::OK, bytes).into_response();
    let headers = resp.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(val) = HeaderValue::from_str(&width.to_string()) {
        headers.insert("x-inkprep-width", val);
    }
    if let Ok(val) = HeaderValue::from_str(&height.to_string()) {
        headers.insert("x-inkprep-height", val);
    }
    let crop_str = format!("{:.5},{:.5},{:.5},{:.5}", crop.x, crop.y, crop.w, crop.h);
    if let Ok(val) = HeaderValue::from_str(&crop_str) {
        headers.insert("x-inkprep-crop", val);
    }
    if let Some(stem) = filename_stem {
        let disposition = format!("inline; filename=\"{stem}-aura.jpg\"");
        if let Ok(val) = HeaderValue::from_str(&disposition) {
            headers.insert(header::CONTENT_DISPOSITION, val);
        }
    }
    resp
}

fn pipeline_error_response(err: PipelineError) -> Response {
    let (status, message) = match err {
        PipelineError::InputTooLarge { .. } => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "This photo is larger than the 25 MB limit.".to_owned(),
        ),
        PipelineError::TooManyPixels { .. } => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "This photo's resolution is too large to process safely.".to_owned(),
        ),
        PipelineError::UnsupportedFormat(msg) => (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            format!("Unsupported image format: {msg}"),
        ),
        PipelineError::DecodeError(_) => (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "We couldn't read this image file. Try a JPEG, PNG, or WebP photo.".to_owned(),
        ),
        PipelineError::InvalidDimensions { .. } => (
            StatusCode::BAD_REQUEST,
            "This image has invalid dimensions.".to_owned(),
        ),
        PipelineError::ResizeError(msg) | PipelineError::EncodeError(msg) => {
            error!(error = %msg, "pipeline processing failure");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong preparing this photo.".to_owned(),
            )
        }
    };
    json_error(status, &message)
}

fn json_error(status: StatusCode, message: &str) -> Response {
    let mut resp = (status, Json(json!({ "error": message }))).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}
